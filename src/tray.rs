use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n::Lang;
use crate::win::{get_system_dpi, wake_hidden_hwnd};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleWindow,
    ShowWindow,
    ToggleServer,
    OpenDownloadsFolder,
    Quit,
}

pub struct AppTray {
    tray: TrayIcon,
    rx: Receiver<TrayAction>,
    item_open: MenuItem,
    item_server: MenuItem,
    item_folder: MenuItem,
    item_quit: MenuItem,
}

impl AppTray {
    pub fn new(
        ctx: egui::Context,
        visible_flag: Arc<AtomicBool>,
        hwnd: isize,
        lang: Lang,
        server_running: bool,
    ) -> Result<Self, String> {
        let menu = Menu::new();
        let item_open = MenuItem::new(lang.pick("Открыть mono.drop", "Open mono.drop"), true, None);
        let item_server = MenuItem::new(server_toggle_label(lang, server_running), true, None);
        let item_folder = MenuItem::new(
            lang.pick("Папка загрузок", "Downloads folder"),
            true,
            None,
        );
        let item_quit = MenuItem::new(lang.pick("Выход", "Quit"), true, None);

        let id_open = item_open.id().clone();
        let id_server = item_server.id().clone();
        let id_folder = item_folder.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_open);
        let _ = menu.append(&item_server);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_folder);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let icon = if get_system_dpi() <= 108 {
            Icon::from_rgba(include_bytes!("../assets/icon_16.rgba").to_vec(), 16, 16)
        } else {
            Icon::from_rgba(include_bytes!("../assets/icon_32.rgba").to_vec(), 32, 32)
        }
        .map_err(|e| e.to_string())?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(lang.pick("mono.drop — локальный обмен", "mono.drop — local LAN drop"))
            .with_icon(icon)
            .build()
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel::<TrayAction>();

        let tx_icon = tx.clone();
        let ctx_icon = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx_icon.send(TrayAction::ToggleWindow);
                wake_hidden_hwnd(hwnd);
                ctx_icon.request_repaint();
            }
        }));

        let ctx_menu = ctx;
        let vis_menu = visible_flag;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let wake_and_paint = || {
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            };
            if event.id == id_open {
                vis_menu.store(true, Ordering::Relaxed);
                let _ = tx.send(TrayAction::ShowWindow);
                wake_and_paint();
            } else if event.id == id_server {
                let _ = tx.send(TrayAction::ToggleServer);
                wake_and_paint();
            } else if event.id == id_folder {
                let _ = tx.send(TrayAction::OpenDownloadsFolder);
                wake_and_paint();
            } else if event.id == id_quit {
                let _ = tx.send(TrayAction::Quit);
                wake_and_paint();
            }
        }));

        Ok(Self {
            tray,
            rx,
            item_open,
            item_server,
            item_folder,
            item_quit,
        })
    }

    pub fn sync_labels(&self, lang: Lang, server_running: bool) {
        self.item_open
            .set_text(lang.pick("Открыть mono.drop", "Open mono.drop"));
        self.item_server
            .set_text(server_toggle_label(lang, server_running));
        self.item_folder
            .set_text(lang.pick("Папка загрузок", "Downloads folder"));
        self.item_quit.set_text(lang.pick("Выход", "Quit"));
    }

    pub fn set_tooltip(&self, text: &str) {
        let _ = self.tray.set_tooltip(Some(text));
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();
        while let Ok(a) = self.rx.try_recv() {
            actions.push(a);
        }
        actions
    }
}

fn server_toggle_label(lang: Lang, running: bool) -> &'static str {
    if running {
        lang.pick("Пауза сервера", "Pause server")
    } else {
        lang.pick("Запустить сервер", "Start server")
    }
}
