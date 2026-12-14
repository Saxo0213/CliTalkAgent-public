#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const WINDOW_LABEL: &str = "main";

fn window_control_capability(url: &tauri::Url) -> tauri::ipc::CapabilityBuilder {
    tauri::ipc::CapabilityBuilder::new("desktop-window-controls")
        .window(WINDOW_LABEL)
        .local(false)
        .remote(format!("{}/*", url.origin().ascii_serialization()))
        .permission("allow-desktop-window-action")
}

#[tauri::command]
async fn desktop_window_action(
    window: tauri::WebviewWindow,
    action: String,
) -> Result<bool, String> {
    let expected: tauri::Url = app_url()
        .parse()
        .map_err(|err| format!("Invalid app URL: {err}"))?;
    let current = window.url().map_err(|err| err.to_string())?;
    if window.label() != WINDOW_LABEL || current.origin() != expected.origin() {
        return Err(String::from(
            "Window controls are restricted to the app origin",
        ));
    }
    match action.as_str() {
        "minimize" => window.minimize(),
        "toggleMaximize" => {
            if window.is_maximized().map_err(|err| err.to_string())? {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }
        "hide" => window.hide(),
        "drag" => window.start_dragging(),
        _ => return Err(String::from("Unsupported window action")),
    }
    .map_err(|err| err.to_string())?;
    window.is_maximized().map_err(|err| err.to_string())
}

fn app_url() -> String {
    std::env::var("CLITALK_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let port = std::env::var("CLITALK_PORT").unwrap_or_else(|_| String::from("4318"));
            format!("http://127.0.0.1:{port}")
        })
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn hide_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.hide();
    }
}

fn build_window(app: &tauri::App) -> tauri::Result<()> {
    let url: tauri::Url = app_url().parse().expect("CLITALK_URL must be a valid URL");
    app.add_capability(window_control_capability(&url))?;
    let marker = format!(
        "if (location.origin === {:?}) {{ window.__CLITALK_DESKTOP__ = true; }}",
        url.origin().ascii_serialization()
    );
    let window = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(url))
        .title("CliTalkAgent")
        .decorations(false)
        .initialization_script(&marker)
        .inner_size(1440.0, 920.0)
        .min_inner_size(960.0, 640.0)
        .visible(false)
        .build()?;
    window.maximize()?;
    window.show()?;
    Ok(())
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "打開 CliTalkAgent", true, None::<&str>)?;
    let hide = MenuItem::with_id(app, "hide", "隱藏視窗", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "真正退出前端", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &hide, &quit])?;

    let mut builder = TrayIconBuilder::new()
        .tooltip("CliTalkAgent")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_window(app),
            "hide" => hide_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![desktop_window_action])
        .setup(|app| {
            build_window(app)?;
            build_tray(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("failed to run CliTalkAgent Tauri frontend");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::ipc::RuntimeCapability;
    use tauri::utils::acl::capability::{CapabilityFile, PermissionEntry};

    #[test]
    fn window_capability_grants_only_window_command_at_configured_origin() {
        for (url, expected) in [
            ("http://127.0.0.1:4318", "http://127.0.0.1:4318/*"),
            ("http://localhost:4320/app", "http://localhost:4320/*"),
        ] {
            let CapabilityFile::Capability(capability) =
                window_control_capability(&url.parse().unwrap()).build()
            else {
                panic!("single capability");
            };
            assert!(!capability.local);
            assert_eq!(capability.windows, ["main"]);
            assert_eq!(capability.remote.unwrap().urls, [expected]);
            assert_eq!(capability.permissions.len(), 1);
            let PermissionEntry::PermissionRef(permission) = &capability.permissions[0] else {
                panic!("single permission");
            };
            assert_eq!(permission.get(), "allow-desktop-window-action");
        }
    }
}
