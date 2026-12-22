use crate::commands::capture::AppState;
use crate::storage::repository::Repository;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tauri::State;

/// Supported platforms with built-in readers (no external tools needed).
const BUILTIN_PLATFORMS: &[&str] = &[
    "mp.weixin.qq.com (WeChat)",
    "x.com / twitter.com (X/Twitter)",
    "Other web pages (via Jina Reader)",
];

#[derive(Serialize, Deserialize)]
pub struct XReaderStatus {
    pub installed: bool,
    pub supported_platforms: Vec<String>,
    pub install_command: String,
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<HashMap<String, String>, String> {
    let repo = Repository::new(state.db.clone());
    repo.get_all_settings()
        .map_err(|e| format!("Failed to get settings: {}", e))
}

#[tauri::command]
pub fn update_setting(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    key: String,
    value: String,
) -> Result<(), String> {
    let repo = Repository::new(state.db.clone());
    repo.update_setting(&key, &value)
        .map_err(|e| format!("Failed to update setting: {}", e))?;
    if key == "language_mode" {
        crate::tray::refresh(&app);
    }
    Ok(())
}

#[tauri::command]
pub fn check_xreader_status() -> Result<XReaderStatus, String> {
    // Built-in readers — no external Python dependencies needed
    let supported_platforms: Vec<String> =
        BUILTIN_PLATFORMS.iter().map(|s| s.to_string()).collect();

    Ok(XReaderStatus {
        installed: true, // Built-in, always available
        supported_platforms,
        install_command: String::new(),
    })
}
