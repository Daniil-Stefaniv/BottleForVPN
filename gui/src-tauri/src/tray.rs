//! Tray-меню GUI: левый клик показывает окно, правый открывает меню.
//! Меню содержит бутылки (старт/стоп/RDP), диагностику, обновление,
//! управление демоном, журналы и полный выход. Список обновляется из TS
//! командой `update_tray`, действия возвращаются ивентом `tray-action`.

use serde::{Deserialize, Serialize};
use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Runtime};

/// Максимум бутылок в tray-меню; хвост схлопывается в «Показать все».
const MAX_TRAY_BOTTLES: usize = 8;

/// Запись о бутылке для tray-меню (приходит из TS после каждого refresh).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrayEntry {
    /// Идентификатор бутылки (для старта/останова).
    pub id: String,
    /// Подпись пункта (имя + состояние, готовит TS).
    pub label: String,
    /// Работает ли бутылка (маркер ● в меню).
    pub running: bool,
    /// Актуальный loopback-порт RDP, если бутылка и проброс доступны.
    pub rdp_port: Option<u16>,
}

/// Действие tray-меню, уходящее фронтенду ивентом `tray-action`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrayAction {
    Start { id: String },
    Stop { id: String },
    Rdp { id: String, port: u16 },
    Refresh,
    Doctor,
    DaemonStart,
    DaemonStop,
    OpenLogs,
}

/// Режет список бутылок до лимита меню; `more` — был ли скрытый хвост.
pub fn truncate_tray_entries(entries: Vec<TrayEntry>) -> (Vec<TrayEntry>, bool) {
    let more = entries.len() > MAX_TRAY_BOTTLES;
    if more {
        (entries.into_iter().take(MAX_TRAY_BOTTLES).collect(), true)
    } else {
        (entries, false)
    }
}

/// Создаёт tray-иконку: ЛКМ — окно, ПКМ — контекстное меню.
pub fn create_tray<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let menu = build_menu(app, &[], false)?;
    tauri::tray::TrayIconBuilder::with_id("main")
        .icon(
            app.default_window_icon()
                .expect("иконка приложения")
                .clone(),
        )
        .tooltip("Погребок · ЛКМ — открыть, ПКМ — меню")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| {
            emit_menu_action(app, event.id().as_ref());
        })
        .build(app)?;
    Ok(())
}

/// Перестраивает меню tray по списку бутылок (команда update_tray).
pub fn update_tray_menu<R: Runtime>(
    app: &AppHandle<R>,
    entries: Vec<TrayEntry>,
) -> tauri::Result<()> {
    let (shown, more) = truncate_tray_entries(entries);
    let menu = build_menu(app, &shown, more)?;
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(menu))?;
    }
    Ok(())
}

/// Собирает системное контекстное меню правой кнопки мыши.
fn build_menu<R: Runtime>(
    app: &AppHandle<R>,
    entries: &[TrayEntry],
    more: bool,
) -> tauri::Result<tauri::menu::Menu<R>> {
    let show = MenuItemBuilder::with_id("show", "Открыть Погребок").build(app)?;
    let doctor = MenuItemBuilder::with_id("doctor", "Диагностика").build(app)?;
    let mut builder = MenuBuilder::new(app).item(&show).item(&doctor);
    if !entries.is_empty() || more {
        builder = builder.separator();
    }
    for entry in entries {
        let title = if entry.running {
            format!("● {}", entry.label)
        } else {
            format!("○ {}", entry.label)
        };
        let mut submenu = SubmenuBuilder::new(app, &title)
            .text(format!("start:{}", entry.id), "Старт")
            .text(format!("stop:{}", entry.id), "Стоп");
        if let Some(port) = entry.rdp_port {
            submenu = submenu.text(
                format!("rdp:{}:{}", entry.id, port),
                format!("Подключить RDP · 127.0.0.1:{port}"),
            );
        }
        builder = builder.item(&submenu.build()?);
    }
    if more {
        builder =
            builder.item(&MenuItemBuilder::with_id("more", "Показать все бутылки").build(app)?);
    }

    let daemon = SubmenuBuilder::new(app, "Демон")
        .text("daemon_start", "Запустить демона")
        .text("daemon_stop", "Остановить демона")
        .build()?;
    builder = builder
        .separator()
        .item(&MenuItemBuilder::with_id("refresh", "Обновить список").build(app)?)
        .item(&daemon)
        .item(&MenuItemBuilder::with_id("open_logs", "Открыть папку логов").build(app)?)
        .separator()
        .item(&MenuItemBuilder::with_id("exit", "Завершить").build(app)?);
    builder.build()
}

fn show_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Превращает id пункта меню в действие. Окно показывается для диагностики
/// и подтверждения остановки демона, даже если приложение было скрыто в tray.
fn emit_menu_action<R: Runtime>(app: &AppHandle<R>, id: &str) {
    match id {
        "show" | "more" => show_main_window(app),
        "doctor" => {
            show_main_window(app);
            let _ = app.emit("tray-action", TrayAction::Doctor);
        }
        "daemon_stop" => {
            show_main_window(app);
            let _ = app.emit("tray-action", TrayAction::DaemonStop);
        }
        "refresh" => {
            let _ = app.emit("tray-action", TrayAction::Refresh);
        }
        "daemon_start" => {
            let _ = app.emit("tray-action", TrayAction::DaemonStart);
        }
        "open_logs" => {
            let _ = app.emit("tray-action", TrayAction::OpenLogs);
        }
        "exit" => {
            if let Err(error) = app.emit("quit-requested", ()) {
                eprintln!("не удалось отправить quit-requested: {error}");
            }
        }
        _ => {
            let action = match id.split_once(':') {
                Some(("start", bottle)) => TrayAction::Start {
                    id: bottle.to_string(),
                },
                Some(("stop", bottle)) => TrayAction::Stop {
                    id: bottle.to_string(),
                },
                Some(("rdp", bottle_and_port)) => {
                    let Some((bottle, port)) = bottle_and_port.rsplit_once(':') else {
                        return;
                    };
                    let Ok(port) = port.parse::<u16>() else {
                        return;
                    };
                    if port == 0 {
                        return;
                    }
                    TrayAction::Rdp {
                        id: bottle.to_string(),
                        port,
                    }
                }
                _ => return,
            };
            if let Err(error) = app.emit("tray-action", &action) {
                eprintln!("не удалось отправить событие tray: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, running: bool) -> TrayEntry {
        TrayEntry {
            id: id.to_string(),
            label: format!("Бутылка {id}"),
            running,
            rdp_port: running.then_some(13389),
        }
    }

    #[test]
    fn truncate_keeps_first_eight_and_marks_overflow() {
        let entries: Vec<TrayEntry> = (0..10).map(|i| entry(&format!("b{i}"), false)).collect();
        let (shown, more) = truncate_tray_entries(entries);
        assert_eq!(shown.len(), 8, "максимум 8 бутылок в меню");
        assert_eq!(shown[0].id, "b0");
        assert_eq!(shown[7].id, "b7");
        assert!(more, "10 бутылок — есть скрытый хвост");
    }

    #[test]
    fn exactly_eight_is_not_overflow() {
        let entries: Vec<TrayEntry> = (0..8).map(|i| entry(&format!("b{i}"), false)).collect();
        let (shown, more) = truncate_tray_entries(entries);
        assert_eq!(shown.len(), 8);
        assert!(!more);
    }

    #[test]
    fn fewer_than_eight_passes_through() {
        let entries = vec![entry("a", true), entry("b", false)];
        let (shown, more) = truncate_tray_entries(entries);
        assert_eq!(shown.len(), 2);
        assert!(!more);
    }

    #[test]
    fn empty_list_is_empty_not_overflow() {
        let (shown, more) = truncate_tray_entries(vec![]);
        assert!(shown.is_empty());
        assert!(!more);
    }
}
