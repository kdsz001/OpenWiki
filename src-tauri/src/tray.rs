//! The menu bar (tray) icon: open, search, and the last few copies.

use crate::capture::recent;
use crate::commands::capture::AppState;
use tauri::menu::{Menu, MenuBuilder, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};

const TRAY_ID: &str = "main";
const RECENT_PREFIX: &str = "recent:";

pub fn setup(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("OpenWiki")
        .menu(&build_menu(app.handle())?)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => crate::show_main_window(app, None),
            "search" => crate::quick_search::open(app),
            "report" => crate::show_main_window(app, Some("digest")),
            "clear-recent" => {
                recent::clear();
                refresh(app);
            }
            "quit" => app.exit(0),
            id => {
                if let Some(id) = id.strip_prefix(RECENT_PREFIX).and_then(|id| id.parse().ok()) {
                    crate::commands::bubble::save_recent_copy(app, id);
                }
            }
        })
        .build(app)?;
    Ok(())
}

/// Rebuilds the menu after the recent copies or the language changed.
pub fn refresh(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let updated = build_menu(app).and_then(|menu| tray.set_menu(Some(menu)));
    if let Err(error) = updated {
        log::warn!("Failed to refresh the tray menu: {}", error);
    }
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let zh = crate::locale::resolve_locale(&app.state::<AppState>().db) != crate::locale::LOCALE_EN_US;
    let word = |chinese: &'static str, english: &'static str| if zh { chinese } else { english };
    let item = |id: &str, text: &str, enabled: bool, key: Option<&str>| {
        MenuItem::with_id(app, id, text, enabled, key)
    };

    let mut menu = MenuBuilder::new(app)
        .item(&item("show", word("打开 OpenWiki", "Open OpenWiki"), true, None)?)
        .item(&item("search", word("快速查找", "Quick Search"), true, Some("CmdOrCtrl+Shift+Y"))?);
    if crate::features::KNOWLEDGE_AND_INSIGHTS {
        menu = menu.item(&item("report", word("生成报告", "Generate Report"), true, None)?);
    }
    menu = menu.separator();

    let copies = recent::list();
    if copies.is_empty() {
        menu = menu.item(&item("no-recent", word("最近没有复制", "No recent copies"), false, None)?);
    } else {
        menu = menu.item(&item(
            "recent-title",
            word("最近复制，点一下收藏", "Recent copies, click to save"),
            false,
            None,
        )?);
        for copy in &copies {
            menu = menu.item(&item(
                &format!("{}{}", RECENT_PREFIX, copy.id),
                &recent::menu_label(copy, zh),
                !copy.saved,
                None,
            )?);
        }
        menu = menu
            .item(&item("clear-recent", word("清空最近复制", "Clear recent copies"), true, None)?);
    }
    menu.separator()
        .item(&item("quit", word("退出", "Quit"), true, None)?)
        .build()
}
