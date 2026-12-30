use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, ColorImage, CursorIcon, FontFamily, FontId, Frame, Key, Layout, Margin,
    Order, Pos2, Rect, RichText, Rounding, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
    ViewportCommand,
};
use mono_core::theme::{
    active_tokens, font_mono, font_mono_medium, font_ui, font_ui_semibold, handle_frameless_resize,
    ThemeMode, ThemeSync,
};
use mono_core::updater::{open_url, UpdaterHandle};
use mono_core::widgets::{
    mini_tag, mono_card, toast_overlay, update_badge_interactive, update_modal_overlay,
    update_settings_row,
};
use qrcode::{Color as QrColor, QrCode};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::config::{
    extract_first_url, format_bytes, generate_token, load_history, AppConfig, DropItem, DropKind,
    DropSource,
};
use crate::i18n::Lang;
use crate::net::{list_lan_interfaces, pick_active_ip, LanInterface, MDNS_HOST};
use crate::server::{DropHub, ServerController, ServerEvent, UploadProgress};
use crate::tray::{AppTray, TrayAction};
use crate::win::{
    apply_dwm_style_for_theme, copy_file_to_clipboard, drain_ipc_paths, hide_hwnd,
    hide_window_and_restore_focus, is_autostart_enabled, is_context_menu_enabled,
    is_window_visible, open_folder, open_in_explorer, park_hwnd_offscreen, pick_files, pick_folder,
    position_hwnd_on_cursor_monitor, read_clipboard_media_only, read_clipboard_payload,
    set_autostart, set_context_menu, should_hide_child_tray, show_window_fullscreen_aware,
    wake_hidden_hwnd, write_clipboard_text, ClipboardPayload, HotkeyHandle, MonitorTarget,
    RevealOptions, SingleInstanceGuard, WindowAnchor,
};

const GITHUB_REPO: &str = "panicattack123123/monodrop";
const MAX_CACHED_THUMBS: usize = 24;

enum BgSignal {
    WakeAndDrainIpc,
    ToggleFromHotkey,
}

pub struct MonodropApp {
    config: AppConfig,
    port_input: String,
    draft_text: String,

    hub: Arc<DropHub>,
    server: Option<ServerController>,
    server_rx: Receiver<ServerEvent>,
    items_cache: Vec<DropItem>,
    connected_clients: usize,
    active_upload: Option<UploadProgress>,
    server_error: Option<String>,

    ifaces: Vec<LanInterface>,
    active_ip: Option<Ipv4Addr>,
    qr_cache: Option<(String, Vec<bool>, usize)>,
    thumbs: HashMap<String, Option<TextureHandle>>,

    show_qr: bool,
    show_settings: bool,
    autostart_cached: bool,
    context_menu_cached: bool,
    status_toast: Option<(String, Instant)>,

    _instance_guard: Arc<SingleInstanceGuard>,
    _shutdown_listener: Option<mono_core::win::GracefulShutdownListener>,
    _tray_sync_watcher: Option<mono_core::win::ChildTraySyncWatcher>,
    hotkey: HotkeyHandle,
    tray_sync_dirty: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    bg_rx: Receiver<BgSignal>,

    tray: Option<AppTray>,
    updater: UpdaterHandle,
    theme: ThemeSync,
    visible_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,

    hwnd: isize,
    dwm_applied: bool,
    startup_stage: u8,
    hide_after_first_frame: bool,
    was_visible: bool,
    pending_reveal: bool,
    reveal_queued_this_frame: bool,
    repaint_burst: u8,
    prev_fg_hwnd: isize,
    temp_topmost: bool,
    force_quit: bool,
}

impl MonodropApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: AppConfig,
        instance_guard: SingleInstanceGuard,
        initial_paths: Vec<PathBuf>,
        start_minimized: bool,
    ) -> Self {
        let theme = ThemeSync::load_and_apply(&cc.egui_ctx);

        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        if start_minimized {
            park_hwnd_offscreen(hwnd);
        } else {
            position_hwnd_on_cursor_monitor(hwnd);
            apply_dwm_style_for_theme(hwnd, theme.tokens.is_dark, theme.tokens.border_colorref());
        }

        let visible_flag = Arc::new(AtomicBool::new(!start_minimized));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let check_updates_flag = Arc::new(AtomicBool::new(config.check_updates));

        let initial_items = load_history();
        let (server_tx, server_rx) = mpsc::channel::<ServerEvent>();
        let hub = DropHub::new(
            initial_items.clone(),
            config.token.clone(),
            config.resolved_save_dir(),
            theme.tokens.is_dark,
            config.lang == Lang::Ru,
            config.auto_copy_text,
            server_tx,
            {
                let vis = visible_flag.clone();
                let ctx_s = cc.egui_ctx.clone();
                move || {
                    if vis.load(Ordering::Relaxed) {
                        ctx_s.request_repaint();
                    } else {
                        wake_hidden_hwnd(hwnd);
                    }
                }
            },
        );

        let ifaces = list_lan_interfaces();
        let active_ip = pick_active_ip(&ifaces, config.preferred_ip.as_deref());

        let mut server_error = None;
        let mut server = match ServerController::new(hub.clone()) {
            Ok(mut ctrl) => {
                if config.server_enabled {
                    ctrl.start(config.port, active_ip);
                    if let Some(err) = ctrl.last_error() {
                        server_error = Some(err.to_string());
                    }
                }
                Some(ctrl)
            }
            Err(e) => {
                server_error = Some(e);
                None
            }
        };

        let server_running = server.as_ref().map(|s| s.is_running()).unwrap_or(false);
        let initial_hide_tray = should_hide_child_tray();
        let tray = if initial_hide_tray {
            None
        } else {
            AppTray::new(
                cc.egui_ctx.clone(),
                visible_flag.clone(),
                hwnd,
                config.lang,
                server_running,
            )
            .ok()
        };

        let tray_sync_dirty = Arc::new(AtomicBool::new(false));
        let _tray_sync_watcher = mono_core::win::ChildTraySyncWatcher::spawn(initial_hide_tray, {
            let dirty = tray_sync_dirty.clone();
            let ctx_t = cc.egui_ctx.clone();
            move |_hide| {
                dirty.store(true, Ordering::SeqCst);
                wake_hidden_hwnd(hwnd);
                ctx_t.request_repaint();
            }
        });

        let updater = {
            let en = check_updates_flag.clone();
            let stop = stop_flag.clone();
            let vis = visible_flag.clone();
            let ctx_u = cc.egui_ctx.clone();
            UpdaterHandle::spawn(
                GITHUB_REPO,
                env!("CARGO_PKG_VERSION"),
                move || en.load(Ordering::Relaxed),
                move || stop.load(Ordering::Relaxed),
                move || {
                    if vis.load(Ordering::Relaxed) {
                        ctx_u.request_repaint();
                    }
                },
            )
        };

        let (bg_tx, bg_rx) = mpsc::channel::<BgSignal>();
        let guard = Arc::new(instance_guard);
        {
            let g = guard.clone();
            let stop = stop_flag.clone();
            let vis = visible_flag.clone();
            let tx_i = bg_tx.clone();
            let ctx_i = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                while g.wait_show_until_stopped() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    vis.store(true, Ordering::Relaxed);
                    let _ = tx_i.send(BgSignal::WakeAndDrainIpc);
                    wake_hidden_hwnd(hwnd);
                    ctx_i.request_repaint();
                }
            });
        }

        let hotkey = HotkeyHandle::spawn(config.hotkey_enabled, {
            let tx_h = bg_tx;
            let ctx_h = cc.egui_ctx.clone();
            move || {
                let _ = tx_h.send(BgSignal::ToggleFromHotkey);
                wake_hidden_hwnd(hwnd);
                ctx_h.request_repaint();
            }
        });

        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let _shutdown_listener = mono_core::win::GracefulShutdownListener::spawn({
            let flag = shutdown_requested.clone();
            let ctx_s = cc.egui_ctx.clone();
            move || {
                flag.store(true, Ordering::SeqCst);
                wake_hidden_hwnd(hwnd);
                ctx_s.request_repaint();
            }
        });

        let autostart_cached = is_autostart_enabled();
        let context_menu_cached = is_context_menu_enabled();
        let port_input = config.port.to_string();
        let show_qr = initial_items.is_empty();

        // Drain any initial paths from CLI / Explorer context menu
        let mut boot_paths = initial_paths;
        boot_paths.extend(drain_ipc_paths());

        // Suppress unused-mut lint if server didn't fail
        let _ = &mut server;

        let mut app = Self {
            config,
            port_input,
            draft_text: String::new(),
            hub,
            server,
            server_rx,
            items_cache: initial_items,
            connected_clients: 0,
            active_upload: None,
            server_error,
            ifaces,
            active_ip,
            qr_cache: None,
            thumbs: HashMap::new(),
            show_qr,
            show_settings: false,
            autostart_cached,
            context_menu_cached,
            status_toast: None,
            _instance_guard: guard,
            _shutdown_listener,
            _tray_sync_watcher,
            hotkey,
            tray_sync_dirty,
            shutdown_requested,
            bg_rx,
            tray,
            updater,
            theme,
            visible_flag,
            stop_flag,
            hwnd,
            dwm_applied: !start_minimized,
            startup_stage: 0,
            hide_after_first_frame: start_minimized,
            was_visible: !start_minimized,
            pending_reveal: false,
            reveal_queued_this_frame: false,
            repaint_burst: 2,
            prev_fg_hwnd: 0,
            temp_topmost: false,
            force_quit: false,
        };

        app.sync_tray_tooltip();
        if !boot_paths.is_empty() {
            app.share_paths(&boot_paths);
        }
        app
    }

    fn is_server_running(&self) -> bool {
        self.server.as_ref().map(|s| s.is_running()).unwrap_or(false)
    }

    fn pair_url(&self) -> Option<String> {
        let ip = self.active_ip?;
        Some(format!(
            "http://{}:{}/?t={}",
            ip, self.config.port, self.config.token
        ))
    }

    fn display_url(&self) -> String {
        match self.active_ip {
            Some(ip) => format!("http://{}:{}", ip, self.config.port),
            None => self
                .config
                .lang
                .pick("Нет активного Wi-Fi / LAN", "No active Wi-Fi / LAN")
                .to_string(),
        }
    }

    fn mdns_pair_url(&self) -> String {
        format!(
            "http://{}:{}/?t={}",
            MDNS_HOST, self.config.port, self.config.token
        )
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    fn sync_tray_tooltip(&self) {
        let Some(ref tray) = self.tray else {
            return;
        };
        let lang = self.config.lang;
        let running = self.is_server_running();
        tray.sync_labels(lang, running);
        let tip = if running {
            if self.connected_clients > 0 {
                format!(
                    "mono.drop — {} ({})",
                    self.display_url(),
                    self.connected_clients
                )
            } else {
                format!("mono.drop — {}", self.display_url())
            }
        } else {
            lang.pick("mono.drop — сервер на паузе", "mono.drop — server paused")
                .to_string()
        };
        tray.set_tooltip(&tip);
    }

    fn toggle_server(&mut self) {
        let lang = self.config.lang;
        if self.is_server_running() {
            if let Some(ref mut srv) = self.server {
                srv.stop();
            }
            self.config.server_enabled = false;
            self.config.save();
            self.server_error = None;
            self.show_toast(lang.pick("Сервер на паузе", "Server paused"));
        } else {
            self.refresh_interfaces(false);
            if let Some(ref mut srv) = self.server {
                srv.start(self.config.port, self.active_ip);
                self.server_error = srv.last_error().map(|s| s.to_string());
            }
            self.config.server_enabled = self.is_server_running();
            self.config.save();
            if self.is_server_running() {
                self.show_toast(lang.pick("Сервер запущен", "Server started"));
            }
        }
        self.sync_tray_tooltip();
    }

    fn refresh_interfaces(&mut self, toast: bool) {
        self.ifaces = list_lan_interfaces();
        self.active_ip = pick_active_ip(&self.ifaces, self.config.preferred_ip.as_deref());
        self.qr_cache = None;
        if let Some(ref mut srv) = self.server {
            srv.refresh_mdns(self.config.port, self.active_ip);
        }
        self.sync_tray_tooltip();
        if toast {
            let msg = self.display_url();
            self.show_toast(msg);
        }
    }

    fn share_paths(&mut self, paths: &[PathBuf]) {
        let mut ok_count = 0usize;
        for p in paths {
            if p.is_file() && self.hub.share_local_file(p.clone(), true).is_ok() {
                ok_count += 1;
            }
        }
        if ok_count > 0 {
            self.items_cache = self.hub.snapshot_items();
            let lang = self.config.lang;
            let msg = if ok_count == 1 {
                lang.pick("Файл добавлен в ленту", "File added to feed")
                    .to_string()
            } else {
                format!("{} {}", ok_count, lang.pick("файлов добавлено", "files added"))
            };
            self.show_toast(msg);
        }
    }

    fn paste_from_clipboard(&mut self, media_only: bool) {
        let payload = if media_only {
            read_clipboard_media_only()
        } else {
            read_clipboard_payload()
        };
        let Some(payload) = payload else {
            if !media_only {
                self.show_toast(
                    self.config
                        .lang
                        .pick("Буфер обмена пуст", "Clipboard is empty"),
                );
            }
            return;
        };
        match payload {
            ClipboardPayload::Files(paths) => self.share_paths(&paths),
            ClipboardPayload::ImagePng(bytes) => match self.hub.share_pc_png_bytes(&bytes, true) {
                Ok(()) => {
                    self.items_cache = self.hub.snapshot_items();
                    self.show_toast(
                        self.config
                            .lang
                            .pick("Скриншот добавлен в ленту", "Screenshot added to feed"),
                    );
                }
                Err(e) => self.show_toast(e),
            },
            ClipboardPayload::Text(text) => {
                self.hub.share_pc_text(text, true);
                self.items_cache = self.hub.snapshot_items();
                self.show_toast(self.config.lang.pick("Текст отправлен", "Text sent"));
            }
        }
    }

    fn send_draft_text(&mut self) {
        let text = self.draft_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.draft_text.clear();
        self.hub.share_pc_text(text, true);
        self.items_cache = self.hub.snapshot_items();
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if self.tray_sync_dirty.swap(false, Ordering::SeqCst) {
            let hide = should_hide_child_tray();
            if hide {
                self.tray = None;
            } else if self.tray.is_none() {
                self.tray = AppTray::new(
                    ctx.clone(),
                    self.visible_flag.clone(),
                    self.hwnd,
                    self.config.lang,
                    self.is_server_running(),
                )
                .ok();
                self.sync_tray_tooltip();
            }
        }

        if let Some(ref tray) = self.tray {
            for act in tray.poll_actions() {
                match act {
                    TrayAction::ToggleWindow => {
                        let show = !self.was_visible;
                        self.set_visible(ctx, show);
                    }
                    TrayAction::ShowWindow => self.set_visible(ctx, true),
                    TrayAction::ToggleServer => self.toggle_server(),
                    TrayAction::OpenDownloadsFolder => open_folder(&self.config.resolved_save_dir()),
                    TrayAction::Quit => {
                        self.quit_app(ctx);
                        return;
                    }
                }
            }
        }

        while let Ok(sig) = self.bg_rx.try_recv() {
            match sig {
                BgSignal::WakeAndDrainIpc => {
                    let paths = drain_ipc_paths();
                    if !paths.is_empty() {
                        self.share_paths(&paths);
                    }
                    self.set_visible(ctx, true);
                }
                BgSignal::ToggleFromHotkey => {
                    let show = !self.was_visible;
                    self.set_visible(ctx, show);
                }
            }
        }

        let mut items_dirty = false;
        while let Ok(ev) = self.server_rx.try_recv() {
            match ev {
                ServerEvent::ItemAdded {
                    from_phone,
                    summary,
                } => {
                    items_dirty = true;
                    if from_phone {
                        self.show_toast(format!("↓ {}", summary));
                    }
                }
                ServerEvent::ItemsChanged => items_dirty = true,
                ServerEvent::ClientsChanged(n) => {
                    self.connected_clients = n;
                    if n > 0 && !self.items_cache.is_empty() {
                        self.show_qr = false;
                    }
                    self.sync_tray_tooltip();
                }
                ServerEvent::UploadProgress(prog) => {
                    self.active_upload = prog;
                }
                ServerEvent::StatusChanged(error) => {
                    self.server_error = error;
                    self.sync_tray_tooltip();
                }
            }
        }
        if items_dirty {
            self.items_cache = self.hub.snapshot_items();
            // Prune stale thumbnail handles for removed items
            let valid_ids: std::collections::HashSet<&str> =
                self.items_cache.iter().map(|i| i.id.as_str()).collect();
            self.thumbs.retain(|k, _| valid_ids.contains(k.as_str()));
        }
    }

    fn reveal_now(&mut self, ctx: &egui::Context) {
        self.theme.sync_now(ctx, self.hwnd);
        self.hub
            .set_theme_and_lang(self.theme.tokens.is_dark, self.config.lang == Lang::Ru);
        let out = show_window_fullscreen_aware(
            self.hwnd,
            RevealOptions {
                width_logical: 440.0,
                height_logical: 640.0,
                anchor: WindowAnchor::Center,
                monitor: MonitorTarget::Cursor,
                always_topmost: false,
                toolwindow: false,
            },
        );
        if out.prev_fg_hwnd != 0 {
            self.prev_fg_hwnd = out.prev_fg_hwnd;
        }
        self.temp_topmost = out.topmost_applied;
        apply_dwm_style_for_theme(
            self.hwnd,
            self.theme.tokens.is_dark,
            self.theme.tokens.border_colorref(),
        );
        self.dwm_applied = true;
    }

    fn set_visible(&mut self, ctx: &egui::Context, show: bool) {
        self.visible_flag.store(show, Ordering::Relaxed);
        if show {
            self.theme.sync_now(ctx, self.hwnd);
            if !self.was_visible || !is_window_visible(self.hwnd) {
                self.was_visible = true;
                self.pending_reveal = true;
                self.reveal_queued_this_frame = true;
                self.dwm_applied = false;
                wake_hidden_hwnd(self.hwnd);
                ctx.request_repaint();
            } else {
                self.reveal_now(ctx);
                self.repaint_burst = 2;
                ctx.request_repaint();
            }
        } else {
            self.was_visible = false;
            self.pending_reveal = false;
            self.reveal_queued_this_frame = false;
            self.repaint_burst = 0;
            let prev = std::mem::take(&mut self.prev_fg_hwnd);
            let drop_tm = std::mem::take(&mut self.temp_topmost);
            hide_window_and_restore_focus(self.hwnd, prev, drop_tm);
        }
    }

    fn cleanup_for_exit(&mut self) {
        if self.force_quit {
            return;
        }
        self.force_quit = true;
        self.stop_flag.store(true, Ordering::SeqCst);
        self._instance_guard.signal_waiter();
        self.hotkey.shutdown();
        if let Some(ref mut srv) = self.server {
            srv.stop();
        }
        self.tray = None;
        self.config.save();
    }

    fn quit_app(&mut self, ctx: &egui::Context) {
        self.cleanup_for_exit();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn ensure_thumb(&mut self, ctx: &egui::Context, id: &str, path: &Path) -> Option<TextureHandle> {
        if let Some(cached) = self.thumbs.get(id) {
            return cached.clone();
        }
        if self.thumbs.len() >= MAX_CACHED_THUMBS {
            self.thumbs.clear();
        }
        // shortcut: sync thumbnail decode capped at 12 MB source files, move to worker thread if needed for huge RAWs
        let ok_size = std::fs::metadata(path)
            .map(|m| m.len() <= 12 * 1024 * 1024)
            .unwrap_or(false);
        let handle = if ok_size {
            load_oriented_image(path).map(|img| {
                let thumb = img.thumbnail(320, 220).to_rgba8();
                let size = [thumb.width() as usize, thumb.height() as usize];
                let color_img = ColorImage::from_rgba_unmultiplied(size, thumb.as_raw());
                ctx.load_texture(format!("thumb_{}", id), color_img, TextureOptions::LINEAR)
            })
        } else {
            None
        };
        self.thumbs.insert(id.to_string(), handle.clone());
        handle
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let running = self.is_server_running();
        let dot_col = if self.server_error.is_some() {
            th.danger
        } else if running {
            th.ok
        } else {
            th.muted
        };

        egui::TopBottomPanel::top("monodrop_top")
            .exact_height(42.0)
            .frame(
                Frame::none()
                    .fill(th.bg)
                    .inner_margin(Margin::symmetric(14.0, 0.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    let drag_resp = ui
                        .horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, dot_col);
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new("mono.drop")
                                    .font(font_mono_medium(14.0))
                                    .color(th.text),
                            );
                            if self.connected_clients > 0 {
                                ui.add_space(4.0);
                                mini_tag(ui, &format!("{} online", self.connected_clients));
                            }
                        })
                        .response
                        .interact(Sense::drag());
                    if drag_resp.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;

                        if ghost_btn(
                            ui,
                            "×",
                            14.0,
                            false,
                            lang.pick("Выход из mono.drop", "Quit mono.drop"),
                        ) {
                            self.quit_app(ctx);
                        }

                        let min_tip = if self.tray.is_some() {
                            lang.pick(
                                "Свернуть в трей (сервер продолжит работу)",
                                "Minimize to tray (server stays active)",
                            )
                        } else {
                            lang.pick("Свернуть", "Minimize")
                        };
                        if ghost_btn(ui, "—", 12.0, false, min_tip) {
                            if self.tray.is_some() {
                                self.set_visible(ctx, false);
                            } else {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }

                        if gear_icon_btn(
                            ui,
                            self.show_settings,
                            lang.pick("Настройки", "Settings"),
                        ) {
                            self.show_settings = !self.show_settings;
                        }

                        if pill_toggle_h(ui, "QR", self.show_qr, 24.0) {
                            self.show_qr = !self.show_qr;
                        }

                        update_badge_interactive(ui, &self.updater, lang == Lang::Ru, 24.0);

                        let avail = ui.available_size();
                        if avail.x > 12.0 {
                            let (_, r) =
                                ui.allocate_exact_size(Vec2::new(avail.x, 24.0), Sense::drag());
                            if r.drag_started() {
                                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                            }
                        }
                    });
                });

                let rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left() - 14.0, rect.bottom() - 0.5),
                        Pos2::new(rect.right() + 14.0, rect.bottom() - 0.5),
                    ],
                    Stroke::new(1.0_f32, th.border),
                );
            });
    }

    fn render_connection_strip(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let running = self.is_server_running();

        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                let status_lbl = if running {
                    lang.pick("Активен", "Live")
                } else {
                    lang.pick("Пауза", "Paused")
                };
                if pill_toggle_h(ui, status_lbl, running, 24.0) {
                    self.toggle_server();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    if ghost_btn(
                        ui,
                        "↻",
                        12.5,
                        false,
                        lang.pick("Обновить LAN IP", "Refresh LAN IP"),
                    ) {
                        self.refresh_interfaces(true);
                    }
                    if folder_icon_btn(
                        ui,
                        lang.pick("Открыть папку загрузок", "Open downloads folder"),
                    ) {
                        open_folder(&self.config.resolved_save_dir());
                    }

                    let url_display = self.display_url();
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let url_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&url_display)
                                        .font(font_mono(11.5))
                                        .color(if running { th.text } else { th.muted }),
                                )
                                .truncate()
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(lang.pick(
                                "Нажмите, чтобы скопировать ссылку с токеном",
                                "Click to copy pairing URL",
                            ));
                        if url_resp.clicked() {
                            if let Some(u) = self.pair_url() {
                                let _ = write_clipboard_text(&u);
                                self.show_toast(lang.pick("Ссылка скопирована", "URL copied"));
                            }
                        }
                    });
                });
            });

            if let Some(ref err) = self.server_error {
                ui.add_space(4.0);
                ui.label(RichText::new(err).font(font_mono(10.5)).color(th.danger));
            }
        });
    }

    fn render_qr_card(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let Some(url) = self.pair_url() else {
            return;
        };

        let needs_gen = self
            .qr_cache
            .as_ref()
            .map(|(cached_url, _, _)| cached_url != &url)
            .unwrap_or(true);
        if needs_gen {
            if let Ok(code) = QrCode::new(url.as_bytes()) {
                let width = code.width();
                let bits: Vec<bool> = code
                    .into_colors()
                    .into_iter()
                    .map(|c| c == QrColor::Dark)
                    .collect();
                self.qr_cache = Some((url.clone(), bits, width));
            }
        }

        let Some((_, ref bits, width)) = self.qr_cache else {
            return;
        };
        let bits = bits.clone();

        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                // Snap QR module size to integer logical pixels & center inside white plate
                let qr_px = 148.0_f32;
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(qr_px), Sense::hover());
                let p = ui.painter();
                p.rect_filled(rect, Rounding::same(6.0), Color32::WHITE);
                let quiet = 2usize;
                let total = (width + quiet * 2) as f32;
                let cell = (qr_px / total).floor().max(2.0);
                let drawn = cell * (width as f32);
                let origin = Pos2::new(
                    (rect.min.x + (qr_px - drawn) * 0.5).round(),
                    (rect.min.y + (qr_px - drawn) * 0.5).round(),
                );
                for y in 0..width {
                    for x in 0..width {
                        if bits[y * width + x] {
                            let min = Pos2::new(origin.x + x as f32 * cell, origin.y + y as f32 * cell);
                            let max = Pos2::new(min.x + cell, min.y + cell);
                            p.rect_filled(Rect::from_min_max(min, max), 0.0, Color32::from_rgb(16, 16, 16));
                        }
                    }
                }

                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(lang.pick("Подключите Pixel", "Pair your Pixel"))
                            .font(font_ui_semibold(13.0))
                            .color(th.text),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(lang.pick(
                            "Наведите камеру телефона на QR-код и добавьте страницу на главный экран — дальше вход без QR.",
                            "Scan with Pixel camera and add to Home screen — token is saved automatically.",
                        ))
                        .font(font_ui(11.5))
                        .color(th.muted),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if pill_button(ui, lang.pick("Копировать IP", "Copy IP")) {
                            let _ = write_clipboard_text(&url);
                            self.show_toast(lang.pick("IP-ссылка скопирована", "IP URL copied"));
                        }
                        if pill_button(ui, ".local") {
                            let _ = write_clipboard_text(&self.mdns_pair_url());
                            self.show_toast(lang.pick("monodrop.local скопирован", "monodrop.local copied"));
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("{}:{}", MDNS_HOST, self.config.port))
                            .font(font_mono(10.5))
                            .color(th.muted),
                    );
                });
            });
        });
    }

    fn render_settings_drawer(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let mut dirty = false;

        mono_card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;

            // Downloads folder
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Папка", "Folder"));
                let folder_str = self.config.resolved_save_dir().display().to_string();
                ui.add(
                    egui::Label::new(
                        RichText::new(mono_core::win::truncate_utf8(&folder_str, 28))
                            .font(font_mono(10.5))
                            .color(th.text),
                    )
                    .truncate(),
                )
                .on_hover_text(&folder_str);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, lang.pick("Выбрать", "Browse")) {
                        if let Some(dir) = pick_folder(
                            self.hwnd,
                            lang.pick("Папка для входящих файлов", "Incoming files folder"),
                        ) {
                            let s = dir.display().to_string();
                            self.config.save_dir = Some(s);
                            self.hub.set_save_dir(dir);
                            dirty = true;
                        }
                    }
                });
            });

            // LAN interface selector
            if !self.ifaces.is_empty() {
                ui.horizontal(|ui| {
                    setting_label(ui, "LAN IP");
                    let cur_ip = self.active_ip;
                    let selected_text = cur_ip
                        .map(|ip| {
                            let name = self
                                .ifaces
                                .iter()
                                .find(|i| i.ip == ip)
                                .map(|i| i.name.as_str())
                                .unwrap_or("LAN");
                            format!("{} ({})", ip, mono_core::win::truncate_utf8(name, 14))
                        })
                        .unwrap_or_else(|| "Auto".into());
                    egui::ComboBox::from_id_salt("lan_iface_combo")
                        .width(235.0)
                        .selected_text(RichText::new(selected_text).font(font_mono(10.5)))
                        .show_ui(ui, |ui| {
                            let is_auto = self.config.preferred_ip.is_none();
                            if ui
                                .selectable_label(is_auto, lang.pick("Авто (рекомендуется)", "Auto (recommended)"))
                                .clicked()
                            {
                                self.config.preferred_ip = None;
                                self.active_ip = pick_active_ip(&self.ifaces, None);
                                self.qr_cache = None;
                                if let Some(ref mut srv) = self.server {
                                    srv.refresh_mdns(self.config.port, self.active_ip);
                                }
                                dirty = true;
                            }
                            for iface in self.ifaces.clone() {
                                let label = format!(
                                    "{} — {}",
                                    iface.ip,
                                    mono_core::win::truncate_utf8(&iface.name, 20)
                                );
                                let sel = self.config.preferred_ip.as_deref()
                                    == Some(iface.ip.to_string().as_str());
                                if ui.selectable_label(sel, label).clicked() {
                                    self.config.preferred_ip = Some(iface.ip.to_string());
                                    self.active_ip = Some(iface.ip);
                                    self.qr_cache = None;
                                    if let Some(ref mut srv) = self.server {
                                        srv.refresh_mdns(self.config.port, self.active_ip);
                                    }
                                    dirty = true;
                                }
                            }
                        });
                });
            }

            // Port
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Порт", "Port"));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.port_input)
                        .desired_width(64.0)
                        .margin(Margin::symmetric(7.0, 3.0))
                        .vertical_align(Align::Center)
                        .font(font_mono(11.0)),
                );
                let apply_clicked = pill_button(ui, lang.pick("Применить", "Apply"));
                if apply_clicked
                    || (resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                {
                    if let Ok(p) = self.port_input.trim().parse::<u16>() {
                        if p >= 1024 {
                            self.config.port = p;
                            self.qr_cache = None;
                            if self.is_server_running() {
                                if let Some(ref mut srv) = self.server {
                                    srv.start(p, self.active_ip);
                                    self.server_error = srv.last_error().map(|s| s.to_string());
                                }
                            }
                            dirty = true;
                            self.sync_tray_tooltip();
                            self.show_toast(format!("Port {}", p));
                        } else {
                            self.port_input = self.config.port.to_string();
                        }
                    } else {
                        self.port_input = self.config.port.to_string();
                    }
                }
            });

            // Optional global hotkey (Ctrl+Alt+D)
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Хоткей", "Hotkey"));
                let hk_on = self.config.hotkey_enabled;
                let lbl = if hk_on {
                    if self.hotkey.is_registered() {
                        "Ctrl+Alt+D ✓"
                    } else {
                        "Ctrl+Alt+D"
                    }
                } else {
                    lang.pick("Выкл (Ctrl+Alt+D)", "Off (Ctrl+Alt+D)")
                };
                if pill_toggle(ui, lbl, hk_on) {
                    self.config.hotkey_enabled = !hk_on;
                    self.hotkey.set_enabled(self.config.hotkey_enabled);
                    dirty = true;
                }
            });

            // Toggles row: auto-copy + Explorer menu + autostart
            ui.horizontal_wrapped(|ui| {
                setting_label(ui, lang.pick("Опции", "Options"));
                if pill_toggle(
                    ui,
                    lang.pick("Авто-буфер", "Auto-copy"),
                    self.config.auto_copy_text,
                ) {
                    self.config.auto_copy_text = !self.config.auto_copy_text;
                    self.hub.set_auto_copy_text(self.config.auto_copy_text);
                    dirty = true;
                }
                if pill_toggle(
                    ui,
                    lang.pick("ПКМ в Проводнике", "Explorer menu"),
                    self.context_menu_cached,
                ) {
                    let target = !self.context_menu_cached;
                    let label = lang.pick("Отправить в mono.drop", "Send to mono.drop");
                    if set_context_menu(target, label).is_ok() {
                        self.context_menu_cached = target;
                    }
                }
                if pill_toggle(
                    ui,
                    lang.pick("Автозапуск", "Autostart"),
                    self.autostart_cached,
                ) {
                    let target = !self.autostart_cached;
                    if set_autostart(target).is_ok() {
                        self.autostart_cached = target;
                    }
                }
            });

            // Security token + Theme + Language
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Доступ", "Access"));
                if pill_button(ui, lang.pick("Сбросить токен", "Reset token")) {
                    let fresh = generate_token();
                    self.config.token = fresh.clone();
                    self.hub.set_token(fresh);
                    self.qr_cache = None;
                    self.show_qr = true;
                    dirty = true;
                    self.show_toast(lang.pick(
                        "Токен сброшен — отсканируйте новый QR",
                        "Token reset — scan the new QR",
                    ));
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, lang.code()) {
                        self.config.lang = lang.toggle();
                        self.hub
                            .set_theme_and_lang(self.theme.tokens.is_dark, self.config.lang == Lang::Ru);
                        self.sync_tray_tooltip();
                        dirty = true;
                    }
                    let is_dark = self.theme.tokens.is_dark;
                    if pill_button(ui, if is_dark { "Dark" } else { "Light" }) {
                        let next = if is_dark {
                            ThemeMode::Light
                        } else {
                            ThemeMode::Dark
                        };
                        self.theme.set_mode(ui.ctx(), self.hwnd, next);
                        self.hub
                            .set_theme_and_lang(self.theme.tokens.is_dark, self.config.lang == Lang::Ru);
                    }
                });
            });

            ui.add_space(2.0);
            let sep_rect = ui.allocate_space(Vec2::new(ui.available_width(), 1.0)).1;
            ui.painter().line_segment(
                [
                    Pos2::new(sep_rect.left(), sep_rect.center().y),
                    Pos2::new(sep_rect.right(), sep_rect.center().y),
                ],
                Stroke::new(1.0_f32, th.border),
            );
            ui.add_space(2.0);
            update_settings_row(ui, &self.updater, lang == Lang::Ru);
        });

        if dirty {
            self.config.save();
        }
    }

    fn render_feed(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;

        if let Some(ref prog) = self.active_upload {
            mono_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "↓ {}",
                            mono_core::win::truncate_utf8(&prog.file_name, 34)
                        ))
                        .font(font_ui_semibold(12.0))
                        .color(th.ok),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format_bytes(prog.received_bytes))
                                .font(font_mono(11.0))
                                .color(th.muted),
                        );
                    });
                });
            });
            ui.add_space(6.0);
        }

        if self.items_cache.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(36.0);
                ui.label(
                    RichText::new(lang.pick(
                        "Перетащите файлы, нажмите Ctrl+V или отправьте с Pixel",
                        "Drop files, press Ctrl+V, or send from Pixel",
                    ))
                    .font(font_ui(12.5))
                    .color(th.muted),
                );
            });
            return;
        }

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} ({})",
                    lang.pick("Лента", "Feed"),
                    self.items_cache.len()
                ))
                .font(font_mono(10.5))
                .color(th.muted),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if subtle_link_btn(ui, lang.pick("Очистить", "Clear")) {
                    self.hub.clear_all(true);
                    self.items_cache.clear();
                    self.thumbs.clear();
                }
            });
        });
        ui.add_space(4.0);

        let items = self.items_cache.clone();
        let mut delete_id: Option<String> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                for item in &items {
                    mono_card(ui, |ui| {
                        // Header row: source badge + time + delete
                        ui.horizontal(|ui| {
                            let src = match item.source {
                                DropSource::Phone => "PIXEL",
                                DropSource::Pc => "PC",
                            };
                            mini_tag(ui, src);
                            ui.label(
                                RichText::new(format_hhmm(item.timestamp_ms))
                                    .font(font_mono(10.0))
                                    .color(th.muted),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ghost_btn(ui, "×", 12.0, false, lang.pick("Удалить", "Remove")) {
                                    delete_id = Some(item.id.clone());
                                }
                            });
                        });

                        ui.add_space(4.0);

                        match item.kind {
                            DropKind::Text => {
                                let text = item.text.as_deref().unwrap_or("");
                                let preview = mono_core::win::truncate_utf8(text, 280);
                                ui.label(
                                    RichText::new(preview)
                                        .font(font_ui(12.5))
                                        .color(th.text),
                                );
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    if pill_button(ui, lang.pick("Копировать", "Copy")) {
                                        let _ = write_clipboard_text(text);
                                        self.show_toast(lang.pick("Скопировано", "Copied"));
                                    }
                                    if let Some(url) = extract_first_url(text) {
                                        if pill_button(ui, lang.pick("Открыть", "Open")) {
                                            open_url(url);
                                        }
                                    }
                                });
                            }
                            DropKind::Image => {
                                if let Some(ref path) = item.file_path {
                                    if let Some(tex) = self.ensure_thumb(ctx, &item.id, path) {
                                        let max_w = ui.available_width().min(360.0);
                                        let orig = tex.size_vec2();
                                        let scale = (max_w / orig.x).min(170.0 / orig.y).min(1.0);
                                        let disp = orig * scale;
                                        let img_resp = ui
                                            .add(
                                                egui::Image::new((tex.id(), disp))
                                                    .rounding(Rounding::same(4.0))
                                                    .sense(Sense::click()),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand);
                                        ui.painter().rect_stroke(
                                            img_resp.rect,
                                            Rounding::same(4.0),
                                            Stroke::new(1.0_f32, th.border),
                                        );
                                        if img_resp.clicked() {
                                            open_in_explorer(path);
                                        }
                                        ui.add_space(4.0);
                                    }
                                }
                                let fname = item.file_name.as_deref().unwrap_or("image");
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {}",
                                        mono_core::win::truncate_utf8(fname, 36),
                                        format_bytes(item.size_bytes)
                                    ))
                                    .font(font_mono(10.5))
                                    .color(th.muted),
                                );
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if let Some(ref path) = item.file_path {
                                        if pill_button(ui, lang.pick("Копировать", "Copy")) {
                                            if copy_file_to_clipboard(path).is_ok() {
                                                self.show_toast(
                                                    lang.pick("Файл в буфере", "File copied"),
                                                );
                                            }
                                        }
                                        if pill_button(ui, lang.pick("В папке", "Show")) {
                                            open_in_explorer(path);
                                        }
                                    }
                                });
                            }
                            DropKind::File => {
                                let fname = item.file_name.as_deref().unwrap_or("file");
                                let ext = Path::new(fname)
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .unwrap_or("FILE")
                                    .to_ascii_uppercase();
                                ui.horizontal(|ui| {
                                    mini_tag(ui, &mono_core::win::truncate_utf8(&ext, 5));
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(mono_core::win::truncate_utf8(fname, 34))
                                                .font(font_ui_semibold(12.5))
                                                .color(th.text),
                                        );
                                        ui.label(
                                            RichText::new(format_bytes(item.size_bytes))
                                                .font(font_mono(10.5))
                                                .color(th.muted),
                                        );
                                    });
                                });
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    if let Some(ref path) = item.file_path {
                                        if pill_button(ui, lang.pick("Копировать", "Copy")) {
                                            if copy_file_to_clipboard(path).is_ok() {
                                                self.show_toast(
                                                    lang.pick("Файл в буфере", "File copied"),
                                                );
                                            }
                                        }
                                        if pill_button(ui, lang.pick("В папке", "Show")) {
                                            open_in_explorer(path);
                                        }
                                    }
                                });
                            }
                        }
                    });
                }
            });

        if let Some(id) = delete_id {
            self.hub.delete_item(&id, true);
            self.items_cache = self.hub.snapshot_items();
            self.thumbs.remove(&id);
        }
    }

    fn render_bottom_composer(&mut self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;

        egui::TopBottomPanel::bottom("monodrop_composer")
            .exact_height(46.0)
            .frame(
                Frame::none()
                    .fill(th.bg)
                    .inner_margin(Margin::symmetric(12.0, 0.0)),
            )
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(panel_rect.left() - 12.0, panel_rect.top() + 0.5),
                        Pos2::new(panel_rect.right() + 12.0, panel_rect.top() + 0.5),
                    ],
                    Stroke::new(1.0_f32, th.border),
                );

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if composer_btn(ui, "+", 28.0, false) {
                        let picked = pick_files(
                            self.hwnd,
                            lang.pick("Выберите файлы для отправки", "Select files to drop"),
                        );
                        if !picked.is_empty() {
                            self.share_paths(&picked);
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        let can_send = !self.draft_text.trim().is_empty();
                        let send_btn = egui::Button::new(
                            RichText::new("↑")
                                .font(font_mono_medium(12.5))
                                .color(if can_send { th.accent_fg } else { th.muted }),
                        )
                        .fill(if can_send { th.accent } else { th.surface })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if can_send { th.accent } else { th.border },
                        ))
                        .rounding(Rounding::same(th.radius_kbd))
                        .min_size(Vec2::new(32.0, 28.0));

                        if ui.add_enabled(can_send, send_btn).clicked() {
                            self.send_draft_text();
                        }

                        if composer_btn(ui, lang.pick("Встав.", "Paste"), 0.0, false) {
                            self.paste_from_clipboard(false);
                        }

                        let input_w = ui.available_width().max(80.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.draft_text)
                                .desired_width(input_w)
                                .min_size(Vec2::new(input_w, 28.0))
                                .margin(Margin::symmetric(8.0, 5.0))
                                .vertical_align(Align::Center)
                                .hint_text(lang.pick("Текст или ссылка...", "Text or link..."))
                                .font(font_ui(12.5)),
                        );

                        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            self.send_draft_text();
                            resp.request_focus();
                        }
                    });
                });
            });
    }

    fn render_drop_overlay(&self, ctx: &egui::Context) {
        let th = self.theme.tokens;
        let lang = self.config.lang;
        egui::Area::new(egui::Id::new("monodrop_drop_overlay"))
            .order(Order::Foreground)
            .fixed_pos(Pos2::ZERO)
            .show(ctx, |ui| {
                let rect = ctx.screen_rect();
                let p = ui.painter();
                p.rect_filled(rect, 0.0, th.bg.gamma_multiply(0.88));
                p.rect_stroke(
                    rect.shrink(14.0),
                    Rounding::same(th.radius_card),
                    Stroke::new(1.5_f32, th.accent),
                );
                p.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    lang.pick("Отпустите, чтобы отправить на Pixel", "Drop to send to Pixel"),
                    font_ui_semibold(15.0),
                    th.text,
                );
            });
    }
}

impl eframe::App for MonodropApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.tokens.clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);
        if self.shutdown_requested.swap(false, Ordering::SeqCst) {
            self.quit_app(ctx);
            return;
        }
        if self.force_quit {
            return;
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.force_quit {
            self.cleanup_for_exit();
            return;
        }

        // Drag & drop files from Explorer onto window
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let paths: Vec<PathBuf> = dropped.into_iter().filter_map(|f| f.path).collect();
            self.share_paths(&paths);
        }

        let queued_now = std::mem::take(&mut self.reveal_queued_this_frame);
        let mut is_vis = self.visible_flag.load(Ordering::Relaxed);

        if self.startup_stage >= 2 {
            if is_vis && !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
                self.dwm_applied = false;
            } else if !is_vis && self.was_visible {
                self.set_visible(ctx, false);
            } else if self.pending_reveal && is_vis && !queued_now {
                self.pending_reveal = false;
                self.reveal_now(ctx);
                self.repaint_burst = 3;
            }
        }

        let mut force_render_frame = false;
        if self.startup_stage == 0 {
            force_render_frame = true;
            self.startup_stage = 1;
            if self.hide_after_first_frame {
                self.was_visible = false;
                self.visible_flag.store(false, Ordering::Relaxed);
                is_vis = false;
            }
            ctx.request_repaint();
        } else if self.startup_stage == 1 {
            self.startup_stage = 2;
            if self.hide_after_first_frame {
                self.hide_after_first_frame = false;
                self.was_visible = false;
                self.visible_flag.store(false, Ordering::Relaxed);
                hide_hwnd(self.hwnd);
                return;
            }
            self.reveal_now(ctx);
            self.was_visible = true;
            self.repaint_burst = 2;
        }

        if is_vis && !self.pending_reveal && !self.dwm_applied {
            apply_dwm_style_for_theme(
                self.hwnd,
                self.theme.tokens.is_dark,
                self.theme.tokens.border_colorref(),
            );
            self.dwm_applied = true;
        }

        if is_vis && !self.pending_reveal {
            if self.theme.poll(ctx, self.hwnd) {
                self.hub
                    .set_theme_and_lang(self.theme.tokens.is_dark, self.config.lang == Lang::Ru);
            }

            // Ctrl+V anywhere pastes clipboard files/screenshots (or text when not typing)
            let ctrl_v = ctx.input(|i| i.modifiers.ctrl && i.key_pressed(Key::V));
            if ctrl_v {
                let typing = ctx.wants_keyboard_input();
                self.paste_from_clipboard(typing);
            }

            if ctx.input(|i| i.key_pressed(Key::Escape))
                && !ctx.wants_keyboard_input()
                && !self.updater.snapshot().modal_open
            {
                if self.show_settings {
                    self.show_settings = false;
                } else if self.tray.is_some() {
                    self.set_visible(ctx, false);
                    is_vis = false;
                }
            }
            handle_frameless_resize(ctx);
        }

        if !is_vis && !force_render_frame {
            return;
        }

        let mut toast_repaint_in: Option<Duration> = None;
        if let Some((_, t)) = &self.status_toast {
            let elapsed = t.elapsed();
            if elapsed >= Duration::from_millis(2800) {
                self.status_toast = None;
            } else {
                toast_repaint_in = Some(Duration::from_millis(2800) - elapsed);
            }
        }

        self.render_top_bar(ctx);
        self.render_bottom_composer(ctx);

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(self.theme.tokens.bg)
                    .inner_margin(Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                self.render_connection_strip(ui);
                ui.add_space(8.0);

                if self.show_settings {
                    self.render_settings_drawer(ui);
                    ui.add_space(8.0);
                }

                if self.show_qr && self.is_server_running() {
                    self.render_qr_card(ui);
                    ui.add_space(8.0);
                }

                self.render_feed(ui, ctx);
            });

        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            self.render_drop_overlay(ctx);
        }

        if let Some((ref msg, _)) = self.status_toast {
            toast_overlay(ctx, "monodrop_toast", msg);
        }

        let mut restart_for_update = false;
        let is_ru = self.config.lang == Lang::Ru;
        update_modal_overlay(ctx, &self.updater, "mono.drop", is_ru, || {
            restart_for_update = true;
        });
        if restart_for_update {
            self.quit_app(ctx);
            return;
        }

        if self.pending_reveal {
            ctx.request_repaint();
            wake_hidden_hwnd(self.hwnd);
        } else if self.startup_stage < 2 {
            ctx.request_repaint();
        } else if self.repaint_burst > 0 {
            self.repaint_burst -= 1;
            ctx.request_repaint();
        } else if let Some(delay) = toast_repaint_in {
            ctx.request_repaint_after(delay);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cleanup_for_exit();
    }
}

// ---------------------------------------------------------------------------
// Small Neutral Studio UI primitives (matching monopress style)
// ---------------------------------------------------------------------------

fn load_oriented_image(path: &Path) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    Some(img)
}

fn format_hhmm(ts_ms: u64) -> String {
    // Convert UTC ms to local HH:MM using Win32 FILETIME->LocalFileTime without adding chrono crate
    let secs = (ts_ms / 1000) as i64;
    let ft_ticks = (secs + 11_644_473_600) * 10_000_000;
    let utc_ft = windows_sys::Win32::Foundation::FILETIME {
        dwLowDateTime: (ft_ticks as u64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft_ticks as u64) >> 32) as u32,
    };
    let mut local_ft = windows_sys::Win32::Foundation::FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut st: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime(&utc_ft, &mut local_ft) != 0
            && windows_sys::Win32::System::Time::FileTimeToSystemTime(&local_ft, &mut st) != 0
    };
    if ok {
        format!("{:02}:{:02}", st.wHour, st.wMinute)
    } else {
        let mins = (secs / 60).rem_euclid(1440);
        format!("{:02}:{:02}", mins / 60, mins % 60)
    }
}

fn ghost_btn(ui: &mut egui::Ui, label: &str, size: f32, active: bool, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let col = if active || hovered { th.text } else { th.muted };
    p.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        FontId::new(size, FontFamily::Proportional),
        col,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

fn pill_toggle(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    pill_toggle_h(ui, label, active, 22.0)
}

fn pill_toggle_h(ui: &mut egui::Ui, label: &str, active: bool, height: f32) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(label)
            .font(font_mono(10.5))
            .color(if active { th.accent_fg } else { th.muted }),
    )
    .fill(if active { th.accent } else { th.surface })
    .stroke(Stroke::new(1.0_f32, if active { th.accent } else { th.border }))
    .rounding(Rounding::same(th.radius_kbd))
    .min_size(Vec2::new(0.0, height));
    ui.add(btn).clicked()
}

fn composer_btn(ui: &mut egui::Ui, label: &str, min_w: f32, active: bool) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(label)
            .font(font_mono(11.0))
            .color(if active { th.accent_fg } else { th.text }),
    )
    .fill(if active { th.accent } else { th.surface })
    .stroke(Stroke::new(1.0_f32, if active { th.accent } else { th.border }))
    .rounding(Rounding::same(th.radius_kbd))
    .min_size(Vec2::new(min_w, 28.0));
    ui.add(btn).clicked()
}

fn pill_button(ui: &mut egui::Ui, label: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(RichText::new(label).font(font_mono(10.5)).color(th.text))
        .fill(th.surface)
        .stroke(Stroke::new(1.0_f32, th.border))
        .rounding(Rounding::same(th.radius_kbd))
        .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn).clicked()
}

fn subtle_link_btn(ui: &mut egui::Ui, text: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font_mono(10.5), Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(4.0, 2.0), Sense::click());
    let col = if resp.hovered() { th.text } else { th.muted };
    ui.painter()
        .galley(rect.min + Vec2::new(2.0, 1.0), galley, col);
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn setting_label(ui: &mut egui::Ui, text: &str) {
    let th = active_tokens(ui.ctx());
    ui.allocate_ui_with_layout(
        Vec2::new(62.0, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(RichText::new(text).font(font_ui(11.0)).color(th.muted));
        },
    );
}

fn gear_icon_btn(ui: &mut egui::Ui, active: bool, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let fg = if active || hovered { th.text } else { th.muted };
    let c = rect.center();
    p.circle_stroke(c, 3.0, Stroke::new(1.4_f32, fg));
    for i in 0..8 {
        let a = (i as f32) * std::f32::consts::FRAC_PI_4;
        let (s, cs) = a.sin_cos();
        p.line_segment(
            [
                Pos2::new(c.x + cs * 4.0, c.y + s * 4.0),
                Pos2::new(c.x + cs * 6.0, c.y + s * 6.0),
            ],
            Stroke::new(1.6_f32, fg),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

fn folder_icon_btn(ui: &mut egui::Ui, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let fg = if hovered { th.text } else { th.muted };
    let c = rect.center();
    let st = Stroke::new(1.3_f32, fg);
    let pts = vec![
        Pos2::new(c.x - 6.0, c.y - 4.5),
        Pos2::new(c.x - 1.5, c.y - 4.5),
        Pos2::new(c.x - 0.2, c.y - 2.8),
        Pos2::new(c.x + 6.0, c.y - 2.8),
        Pos2::new(c.x + 6.0, c.y + 4.8),
        Pos2::new(c.x - 6.0, c.y + 4.8),
    ];
    p.add(egui::Shape::closed_line(pts, st));
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}
