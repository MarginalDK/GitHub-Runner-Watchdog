mod commands;
mod config;
mod diag;
mod events;
mod github;
mod monitor;
mod runner;
mod tray;
mod updater;
mod wsl;

use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

use crate::config::Config;
use crate::events::EventLog;
use crate::monitor::{Monitor, Shared, Status};

/// Argument som autostart giver appen, så vinduet ikke vises ved login.
const AUTOSTART_ARG: &str = "--autostart";

pub fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        // Kun én kopi af appen; starter man den igen, vises vinduet blot.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec![AUTOSTART_ARG])))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updater::UpdateState::default())
        .setup(|app| {
            // Ingen Dock-ikon på macOS – appen lever i menulinjen.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let config_path = app.path().app_config_dir()?.join("config.json");
            let log_path = app.path().app_log_dir()?.join("watchdog.log");

            let mut cfg = Config::load(&config_path);
            if cfg.runner_dir.is_none() {
                cfg.runner_dir = config::guess_runner_dir();
            }
            // Slå "start ved login" til første gang (ikke i udviklingsbuilds,
            // hvor binæren ligger i target/debug).
            if !cfg.autostart_initialized && !cfg!(debug_assertions) {
                if let Err(e) = app.autolaunch().enable() {
                    eprintln!("Kunne ikke slå autostart til: {e}");
                }
                cfg.autostart_initialized = true;
            }
            let _ = cfg.save(&config_path);

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let shared = Arc::new(Shared {
                config: Mutex::new(cfg),
                config_path,
                status: Mutex::new(Status::default()),
                events: Arc::new(EventLog::new(log_path)),
                tx,
            });
            app.manage(shared.clone());

            let tray = tray::create(app.handle())?;
            app.manage(tray.clone());
            let monitor = Monitor::new(app.handle().clone(), shared, tray, rx);
            tauri::async_runtime::spawn(monitor.run());
            updater::start(app.handle().clone());

            let autostarted = std::env::args().any(|a| a == AUTOSTART_ARG);
            if !autostarted {
                show_main_window(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Luk-knappen skjuler kun vinduet – overvågningen fortsætter.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::get_settings,
            commands::save_settings,
            commands::pick_runner_dir,
            commands::check_runner_dir,
            commands::start_runner,
            commands::stop_runner,
            commands::reconnect_runner,
            commands::save_token,
            commands::delete_token,
            commands::test_token,
            commands::set_autostart,
            commands::open_runner_dir,
            commands::open_log_file,
            commands::get_update,
            commands::check_update,
            commands::install_update,
        ])
        .build(tauri::generate_context!())
        .expect("kunne ikke starte Runner Watchdog");

    app.run(|app, event| match event {
        // Bliv kørende i baggrunden, når vinduet lukkes.
        RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main_window(app),
        _ => {
            let _ = app;
        }
    });
}
