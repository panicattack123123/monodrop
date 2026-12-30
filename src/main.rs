#![windows_subsystem = "windows"]

mod app;
mod config;
mod i18n;
mod net;
mod server;
mod tray;
mod win;

use std::path::PathBuf;
use std::sync::Arc;

use app::MonodropApp;
use config::AppConfig;
use eframe::egui;
use win::{stage_ipc_paths, SingleInstanceGuard};

fn main() -> eframe::Result<()> {
    mono_core::updater::cleanup_old_update_files();
    mono_core::win::enable_per_monitor_dpi();

    let mut start_minimized = false;
    let mut cli_paths: Vec<PathBuf> = Vec::new();

    for arg in std::env::args().skip(1) {
        if arg == "--minimized" {
            start_minimized = true;
        } else if arg == "--no-tray" {
            // handled by mono_core::win::should_hide_child_tray()
        } else if !arg.starts_with("--") {
            let p = PathBuf::from(&arg);
            if p.is_file() {
                cli_paths.push(p);
            }
        }
    }

    let staged_ipc_file = stage_ipc_paths(&cli_paths);

    let guard = match SingleInstanceGuard::acquire() {
        Some(g) => {
            if let Some(f) = staged_ipc_file {
                let _ = std::fs::remove_file(f);
            }
            g
        }
        None => return Ok(()),
    };

    let config = AppConfig::load();

    let app_icon = Arc::new(egui::IconData {
        rgba: include_bytes!("../assets/icon_64.rgba").to_vec(),
        width: 64,
        height: 64,
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mono.drop")
            .with_icon(app_icon)
            .with_inner_size([440.0, 640.0])
            .with_min_inner_size([400.0, 500.0])
            .with_decorations(false)
            .with_transparent(false)
            .with_active(!start_minimized)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "mono.drop",
        options,
        Box::new(move |cc| {
            Ok(Box::new(MonodropApp::new(
                cc,
                config,
                guard,
                cli_paths,
                start_minimized,
            )))
        }),
    )
}
