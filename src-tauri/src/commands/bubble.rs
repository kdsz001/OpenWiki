//! Commands behind the round bubble and the tray's recent copies.

use super::capture::{save_capture, AppState};
use crate::capture::recent;
use crate::storage::repository::Repository;
use tauri::{AppHandle, Emitter, State};

/// Undoes a save made a moment ago from the bubble.
#[tauri::command]
pub fn undo_capture(
    app: AppHandle,
    state: State<'_, AppState>,
    content_id: String,
) -> Result<(), String> {
    let hash = Repository::new(state.db.clone())
        .get_content_by_id(&content_id)
        .ok()
        .flatten()
        .map(|content| content.content_hash);
    super::storage::delete_content(state, content_id.clone())?;
    let _ = app.emit("content:merged", serde_json::json!({ "removed": [content_id] }));
    if hash.is_some_and(|hash| recent::set_saved(&hash, false)) {
        crate::tray::refresh(&app);
    }
    Ok(())
}

/// Adds a note to something saved a moment ago from the bubble.
#[tauri::command]
pub fn set_capture_note(
    app: AppHandle,
    state: State<'_, AppState>,
    content_id: String,
    note: String,
) -> Result<(), String> {
    Repository::new(state.db.clone())
        .update_user_note(&content_id, note.trim())
        .map_err(|e| e.to_string())?;
    let _ = app.emit("content:url-fetched", serde_json::json!({ "id": content_id }));
    Ok(())
}

/// Saves one of the tray's recent copies, then shows the round bubble as confirmation.
pub fn save_recent_copy(app: &AppHandle, id: u64) {
    let app = app.clone();
    // Saving a picture copies files, which must not hold up the menu.
    std::thread::spawn(move || {
        let Some(copy) = recent::get(id) else { return };
        let mut event = copy.event.clone();
        // Saving moves the picture away, and the list may still need it if the save is undone.
        if let Some(path) = event.image_path.take() {
            event.image_path = recent::duplicate_image(&path);
        }
        match save_capture(&app, event, None) {
            Ok(content) => {
                crate::capture::detector::confirm_saved_with_bubble(&app, &copy.event, &content.id)
            }
            Err(error) if error == "Moved to top" => {
                recent::set_saved(&copy.hash, true);
                crate::tray::refresh(&app);
            }
            Err(error) => log::error!("Failed to save a recent copy: {}", error),
        }
    });
}
