//! ⌘⇧Y: opens the main window with the search box ready. Copying a result goes straight back to
//! the app the user came from.

use crate::commands::capture::AppState;
use crate::storage::repository::Repository;
use crate::window_focus::{self, PreviousApp};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

struct CameFrom {
    app: Option<PreviousApp>,
    window_was_hidden: bool,
}

static CAME_FROM: Mutex<Option<CameFrom>> = Mutex::new(None);

pub fn open(app: &AppHandle) {
    let window_was_hidden = app
        .get_webview_window("main")
        .and_then(|win| win.is_visible().ok())
        .is_some_and(|visible| !visible);
    // Pressed again while OpenWiki is already in front: the first origin still counts.
    if let Some(previous) = window_focus::current() {
        if let Ok(mut from) = CAME_FROM.lock() {
            *from = Some(CameFrom { app: Some(previous), window_was_hidden });
        }
    }
    crate::show_main_window(app, None);
    let _ = app.emit("quick-search:open", ());
}

/// The search was closed without copying: stay in OpenWiki.
#[tauri::command]
pub fn forget_quick_search_origin() {
    if let Ok(mut from) = CAME_FROM.lock() {
        *from = None;
    }
}

/// Puts a saved item back on the clipboard: the text, the link, or the picture.
#[tauri::command]
pub fn copy_content(state: State<'_, AppState>, id: String) -> Result<(), String> {
    use crate::capture::clipboard::{write_image_suppressed, write_text_suppressed};

    let content = Repository::new(state.db.clone())
        .get_content_by_id(&id)
        .map_err(|e| e.to_string())?
        .ok_or("Content not found")?;
    if let Some(path) = content.image_path.as_deref() {
        return write_image_suppressed(path);
    }
    let text = match content.content_type.as_str() {
        "url" => content.source_url.or(content.raw_text),
        _ => content.raw_text.or(content.source_url),
    };
    write_text_suppressed(&text.filter(|t| !t.is_empty()).ok_or("Nothing to copy")?)
}

/// Called after a result was copied. Returns to the app the shortcut was pressed in, if any.
#[tauri::command]
pub fn return_from_quick_search(app: AppHandle) {
    let Some(from) = CAME_FROM.lock().ok().and_then(|mut from| from.take()) else {
        return;
    };
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if from.window_was_hidden {
            crate::hide_main_window(&handle);
        }
        if let Some(previous) = from.app {
            previous.activate();
        }
    });
}
