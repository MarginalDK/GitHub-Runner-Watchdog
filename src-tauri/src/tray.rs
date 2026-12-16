//! Ikon i menulinjen (macOS) / systembakken (Windows) med farve efter status.

use std::sync::Arc;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, Wry};

use crate::monitor::{Cmd, Health, Shared};

const GREEN: &[u8] = include_bytes!("../icons/tray/green.png");
const BLUE: &[u8] = include_bytes!("../icons/tray/blue.png");
const YELLOW: &[u8] = include_bytes!("../icons/tray/yellow.png");
const RED: &[u8] = include_bytes!("../icons/tray/red.png");
const GREY: &[u8] = include_bytes!("../icons/tray/grey.png");

pub struct Tray {
    icon: TrayIcon,
    status: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
    update: MenuItem<Wry>,
}

fn icon_bytes(health: Health) -> &'static [u8] {
    match health {
        Health::Online => GREEN,
        Health::Busy => BLUE,
        Health::Starting | Health::Reconnecting => YELLOW,
        Health::Stopped | Health::Offline | Health::NeedsReconfigure | Health::Error => RED,
        Health::Paused | Health::NotConfigured => GREY,
    }
}

pub fn create(app: &AppHandle) -> tauri::Result<Arc<Tray>> {
    let status = MenuItem::with_id(app, "status", "Starter…", false, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "Åbn Runner Watchdog", true, None::<&str>)?;
    let reconnect = MenuItem::with_id(app, "reconnect", "Genopret forbindelse", true, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Stop runner", true, None::<&str>)?;
    let update = MenuItem::with_id(app, "update", "Søg efter opdateringer", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Afslut Runner Watchdog", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &show,
            &reconnect,
            &toggle,
            &PredefinedMenuItem::separator(app)?,
            &update,
            &quit,
        ],
    )?;

    let icon = TrayIconBuilder::with_id("main")
        .icon(Image::from_bytes(YELLOW)?)
        .tooltip("Runner Watchdog")
        .menu(&menu)
        // macOS: menuen åbnes ved klik. Windows: venstreklik åbner vinduet, højreklik menuen.
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| {
            let shared = app.state::<Arc<Shared>>();
            match event.id().as_ref() {
                "show" => crate::show_main_window(app),
                "reconnect" => shared.send(Cmd::Restart),
                "toggle" => {
                    let paused = shared.config().paused;
                    shared.send(if paused { Cmd::Start } else { Cmd::Stop });
                }
                "update" => {
                    // Vis vinduet med opdaterings-popup'en (og søg igen, hvis der ikke er fundet en).
                    crate::show_main_window(app);
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = crate::updater::check(&app, true).await;
                    });
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(|_tray, _event| {
            #[cfg(not(target_os = "macos"))]
            {
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = _event {
                    crate::show_main_window(_tray.app_handle());
                }
            }
        })
        .build(app)?;

    Ok(Arc::new(Tray { icon, status, toggle, update }))
}

impl Tray {
    pub fn update(&self, health: Health, title: &str, runner_name: Option<&str>, paused: bool) {
        if let Ok(img) = Image::from_bytes(icon_bytes(health)) {
            let _ = self.icon.set_icon(Some(img));
        }
        let name = runner_name.unwrap_or("GitHub runner");
        let _ = self.icon.set_tooltip(Some(format!("{name}: {title}")));
        let _ = self.status.set_text(format!("{name}: {title}"));
        let _ = self.toggle.set_text(if paused { "Start runner" } else { "Stop runner" });
    }

    /// Viser en fundet opdatering i menuen.
    pub fn set_update(&self, version: Option<&str>) {
        let text = match version {
            Some(v) => format!("Installér version {v}…"),
            None => "Søg efter opdateringer".into(),
        };
        let _ = self.update.set_text(text);
    }
}
