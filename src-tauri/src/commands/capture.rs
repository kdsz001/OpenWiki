use crate::capture::content::{compute_hash, detect_url};
use crate::storage::database::Database;
use crate::storage::models::{CaptureEvent, CapturedContent, ContentType};
use chrono::Utc;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager, State};

const THUMBNAIL_WIDTH: u32 = 200;
const MIN_SUMMARY_CHARS: usize = 50;
const URL_IMPORT_BATCH_SIZE: usize = 50;
const URL_FETCH_CONCURRENCY_LIMIT: usize = 6;
const MAX_URL_IMPORT_ENTRIES: usize = 10_000;
const MAX_IMPORTED_URL_LENGTH: usize = 4_096;

static URL_FETCH_SEMAPHORE: Lazy<tokio::sync::Semaphore> =
    Lazy::new(|| tokio::sync::Semaphore::new(URL_FETCH_CONCURRENCY_LIMIT));

pub struct AppState {
    pub db: Arc<Database>,
    /// Stores the latest pending capture for the bubble window to retrieve.
    pub pending_capture: Arc<Mutex<Option<serde_json::Value>>>,
    /// Temporarily suppresses macOS Reopen from pulling the main window forward.
    pub suppress_reopen_until: Arc<Mutex<Option<Instant>>>,
    /// Screen layout for the football bubble style (None while the classic bubble is used).
    pub football_layout: Arc<Mutex<Option<serde_json::Value>>>,
}

fn summary_char_count(text: &str) -> usize {
    text.trim().chars().count()
}

#[derive(Debug, Deserialize)]
pub struct MarkdownImportEntry {
    pub file_name: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct MarkdownImportResult {
    pub imported: Vec<CapturedContent>,
    pub skipped_duplicates: usize,
    pub skipped_invalid: usize,
    pub failed: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ContentImportEntry {
    pub file_name: String,
    pub kind: String,
    pub text: Option<String>,
    pub data_base64: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ContentImportResult {
    pub imported: Vec<CapturedContent>,
    pub skipped_duplicates: usize,
    pub skipped_invalid: usize,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UrlImportEntry {
    pub url: String,
}

#[derive(Debug, Serialize)]
pub struct UrlImportQueuedResult {
    pub job_id: String,
    pub total: usize,
    pub batch_size: usize,
}

#[derive(Debug, Clone, Serialize)]
struct UrlImportProgressEvent {
    job_id: String,
    total: usize,
    processed: usize,
    imported: usize,
    skipped_duplicates: usize,
    skipped_invalid: usize,
    failed: usize,
    imported_ids: Vec<String>,
    first_failure: Option<String>,
    done: bool,
}

#[derive(Debug, Default, PartialEq)]
struct PreparedUrlImport {
    urls: Vec<String>,
    skipped_duplicates: usize,
    skipped_invalid: usize,
}

/// Get the captures directory, creating it if necessary.
fn get_captures_dir() -> Result<PathBuf, String> {
    crate::capture::image_lifecycle::captures_dir()
}

/// Get the thumbnails directory, creating it if necessary.
fn get_thumbnails_dir() -> Result<PathBuf, String> {
    crate::capture::image_lifecycle::thumbnails_dir()
}

fn is_markdown_file(file_name: &str) -> bool {
    let lower = file_name.to_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

fn is_text_file(file_name: &str) -> bool {
    file_name.to_lowercase().ends_with(".txt")
}

fn is_supported_image_file(file_name: &str) -> bool {
    let lower = file_name.to_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

fn is_supported_document_file(file_name: &str) -> bool {
    let lower = file_name.to_lowercase();
    lower.ends_with(".pdf") || lower.ends_with(".docx") || lower.ends_with(".pptx")
}

fn is_pdf_file(file_name: &str) -> bool {
    file_name.to_lowercase().ends_with(".pdf")
}

fn title_from_markdown_filename(file_name: &str) -> String {
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported Markdown")
        .to_string()
}

fn title_from_filename(file_name: &str, fallback: &str) -> String {
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn markdown_has_h1(content: &str) -> bool {
    content.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("# ") && trimmed.trim_start_matches('#').trim().len() > 0
    })
}

fn normalize_imported_markdown(file_name: &str, content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    if markdown_has_h1(trimmed) {
        Some(trimmed.to_string())
    } else {
        Some(format!(
            "# {}\n\n{}",
            title_from_markdown_filename(file_name),
            trimmed
        ))
    }
}

fn normalize_imported_text(file_name: &str, content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!(
        "# {}\n\n{}",
        title_from_filename(file_name, "Imported Text"),
        trimmed
    ))
}

fn normalize_imported_url(value: &str) -> Option<String> {
    if value.len() > MAX_IMPORTED_URL_LENGTH {
        return None;
    }

    let trimmed = value
        .trim()
        .trim_start_matches(|c: char| matches!(c, '"' | '\'' | '<' | '(' | '['))
        .trim_end_matches(|c: char| matches!(c, '"' | '\'' | '>' | ')' | ']' | ',' | '.'));

    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }

    let mut parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }

    // Fragments do not affect the fetched document and would create duplicate records.
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

fn validate_url_import_count(count: usize) -> Result<(), String> {
    if count > MAX_URL_IMPORT_ENTRIES {
        return Err(format!(
            "A single URL import is limited to {} links",
            MAX_URL_IMPORT_ENTRIES
        ));
    }
    Ok(())
}

fn prepare_url_import(entries: &[UrlImportEntry]) -> PreparedUrlImport {
    let mut prepared = PreparedUrlImport::default();
    let mut seen = HashSet::new();

    for entry in entries {
        let Some(url) = normalize_imported_url(&entry.url) else {
            prepared.skipped_invalid += 1;
            continue;
        };

        if seen.insert(url.clone()) {
            prepared.urls.push(url);
        } else {
            prepared.skipped_duplicates += 1;
        }
    }

    prepared
}

fn looks_like_cid_garbled_pdf_text(text: &str) -> bool {
    let marker_count = text.matches("(cid:").count();
    if marker_count < 8 {
        return false;
    }

    let char_count = text.chars().count().max(1);
    let estimated_marker_chars = marker_count * "(cid:0000)".len();
    marker_count >= 50 || estimated_marker_chars * 100 / char_count >= 5
}

fn safe_import_extension(file_name: &str) -> String {
    Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif"))
        .unwrap_or_else(|| "png".to_string())
}

fn safe_document_extension(file_name: &str) -> String {
    Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "pdf" | "docx" | "pptx"))
        .unwrap_or_else(|| "pdf".to_string())
}

fn write_imported_image_temp(file_name: &str, data_base64: &str) -> Result<PathBuf, String> {
    use base64::Engine;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .map_err(|e| format!("Invalid image data: {}", e))?;

    if bytes.is_empty() {
        return Err("Image file is empty".to_string());
    }

    image::load_from_memory(&bytes).map_err(|e| format!("Unsupported image file: {}", e))?;

    let temp_dir = std::env::temp_dir().join("openwiki-imports");
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create import temp directory: {}", e))?;

    let temp_path = temp_dir.join(format!(
        "{}.{}",
        uuid::Uuid::new_v4(),
        safe_import_extension(file_name)
    ));
    std::fs::write(&temp_path, bytes)
        .map_err(|e| format!("Failed to write imported image: {}", e))?;

    Ok(temp_path)
}

fn write_imported_document_temp(file_name: &str, data_base64: &str) -> Result<PathBuf, String> {
    use base64::Engine;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .map_err(|e| format!("Invalid document data: {}", e))?;

    if bytes.is_empty() {
        return Err("Document file is empty".to_string());
    }

    let temp_dir = std::env::temp_dir().join("openwiki-imports");
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create import temp directory: {}", e))?;

    let temp_path = temp_dir.join(format!(
        "{}.{}",
        uuid::Uuid::new_v4(),
        safe_document_extension(file_name)
    ));
    std::fs::write(&temp_path, bytes)
        .map_err(|e| format!("Failed to write imported document: {}", e))?;

    Ok(temp_path)
}

fn markitdown_command_candidates(app: &tauri::AppHandle) -> Vec<(String, Vec<String>)> {
    let mut candidates = Vec::new();

    if let Ok(path) = std::env::var("OPENWIKI_MARKITDOWN_BIN") {
        if !path.trim().is_empty() {
            candidates.push((path, Vec::new()));
        }
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        for path in [
            #[cfg(target_os = "windows")]
            resource_dir.join("markitdown/bin/openwiki-markitdown.exe"),
            #[cfg(target_os = "windows")]
            resource_dir.join("markitdown/openwiki-markitdown.exe"),
            #[cfg(target_os = "windows")]
            resource_dir.join("markitdown/venv/Scripts/markitdown.exe"),
            #[cfg(target_os = "windows")]
            resource_dir.join("resources/markitdown/bin/openwiki-markitdown.exe"),
            #[cfg(target_os = "windows")]
            resource_dir.join("resources/markitdown/venv/Scripts/markitdown.exe"),
            resource_dir.join("markitdown/bin/openwiki-markitdown"),
            resource_dir.join("markitdown/openwiki-markitdown"),
            resource_dir.join("markitdown/venv/bin/markitdown"),
            resource_dir.join("resources/markitdown/bin/openwiki-markitdown"),
            resource_dir.join("resources/markitdown/venv/bin/markitdown"),
        ] {
            candidates.push((path.to_string_lossy().to_string(), Vec::new()));
        }
    }

    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        #[cfg(target_os = "windows")]
        candidates.push((
            Path::new(&manifest_dir)
                .join("resources/markitdown/bin/openwiki-markitdown.exe")
                .to_string_lossy()
                .to_string(),
            Vec::new(),
        ));
        candidates.push((
            Path::new(&manifest_dir)
                .join("resources/markitdown/bin/openwiki-markitdown")
                .to_string_lossy()
                .to_string(),
            Vec::new(),
        ));
        candidates.push((
            Path::new(&manifest_dir)
                .join("resources/markitdown/venv/bin/markitdown")
                .to_string_lossy()
                .to_string(),
            Vec::new(),
        ));
    }

    for path in [
        #[cfg(target_os = "windows")]
        "markitdown.exe",
        #[cfg(target_os = "windows")]
        "openwiki-markitdown.exe",
        "markitdown",
        #[cfg(not(target_os = "windows"))]
        "/opt/homebrew/bin/markitdown",
        #[cfg(not(target_os = "windows"))]
        "/usr/local/bin/markitdown",
    ] {
        candidates.push((path.to_string(), Vec::new()));
    }

    for python in [
        #[cfg(target_os = "windows")]
        "py",
        #[cfg(target_os = "windows")]
        "python",
        #[cfg(not(target_os = "windows"))]
        "python3",
        #[cfg(not(target_os = "windows"))]
        "python",
        #[cfg(not(target_os = "windows"))]
        "/opt/homebrew/bin/python3",
        #[cfg(not(target_os = "windows"))]
        "/usr/local/bin/python3",
    ] {
        let args = if cfg!(target_os = "windows") && python == "py" {
            vec!["-3".to_string(), "-m".to_string(), "markitdown".to_string()]
        } else {
            vec!["-m".to_string(), "markitdown".to_string()]
        };
        candidates.push((python.to_string(), args));
    }

    candidates
}

fn command_path_missing(command: &str) -> bool {
    let looks_like_path =
        command.contains('/') || command.contains('\\') || Path::new(command).is_absolute();
    looks_like_path && !Path::new(command).exists()
}

fn hidden_command(command: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(command);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn convert_document_with_markitdown(app: &tauri::AppHandle, path: &Path) -> Result<String, String> {
    let file_arg = path.to_string_lossy().to_string();
    let mut attempted = Vec::new();

    for (command, mut args) in markitdown_command_candidates(app) {
        if command_path_missing(&command) {
            attempted.push(command);
            continue;
        }

        args.push(file_arg.clone());
        let output = match hidden_command(&command).args(&args).output() {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                attempted.push(command);
                continue;
            }
            Err(e) => return Err(format!("Failed to run MarkItDown: {}", e)),
        };

        if output.status.success() {
            let markdown = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if markdown.is_empty() {
                return Err("文档转换后没有提取到文字".to_string());
            }
            return Ok(markdown);
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !stderr.contains("No module named markitdown")
            && !stderr.contains("No module named 'markitdown'")
        {
            return Err(format!(
                "MarkItDown 转换失败{}",
                if stderr.is_empty() {
                    "".to_string()
                } else {
                    format!(": {}", stderr)
                }
            ));
        }

        attempted.push(format!("{} {}", command, args.join(" ")));
    }

    Err(format!(
        "缺少文档转换器 MarkItDown，暂时无法导入 PDF/Word/PPT。尝试过：{}",
        attempted.join(", ")
    ))
}

fn convert_pdf_with_ocr(path: &Path) -> Result<String, String> {
    let path_arg = path.to_string_lossy().to_string();
    let text = crate::capture::ocr::recognize_text(&path_arg)?;
    let trimmed = text.trim();
    if trimmed.chars().count() < 20 {
        return Err("PDF OCR 后没有提取到足够文字".to_string());
    }
    Ok(trimmed.to_string())
}

/// Generate a thumbnail (200px wide, preserving aspect ratio) and save it.
/// Returns the thumbnail path if successful.
fn generate_thumbnail_in(
    source_path: &Path,
    id: &str,
    thumbnails_dir: &Path,
) -> Result<PathBuf, String> {
    let img = image::open(source_path)
        .map_err(|e| format!("Failed to open image for thumbnail: {}", e))?;

    let (orig_width, orig_height) = (img.width(), img.height());
    if orig_width == 0 || orig_height == 0 {
        return Err("Image has zero dimensions".to_string());
    }

    // Calculate new height preserving aspect ratio
    let new_width = THUMBNAIL_WIDTH.min(orig_width);
    let new_height = (orig_height as f64 * new_width as f64 / orig_width as f64) as u32;

    let thumbnail = img.thumbnail(new_width, new_height);

    let thumb_filename = format!("{}_thumb.png", id);
    let thumb_path = thumbnails_dir.join(&thumb_filename);

    thumbnail
        .save(&thumb_path)
        .map_err(|e| format!("Failed to save thumbnail: {}", e))?;

    log::info!(
        "Thumbnail generated: {} ({}x{} -> {}x{})",
        thumb_path.display(),
        orig_width,
        orig_height,
        new_width,
        new_height
    );
    Ok(thumb_path)
}

struct ImageStorageDirs {
    captures: PathBuf,
    pending: PathBuf,
    thumbnails: PathBuf,
}

impl ImageStorageDirs {
    fn production() -> Result<Self, String> {
        Ok(Self {
            captures: get_captures_dir()?,
            pending: crate::capture::image_lifecycle::pending_images_dir()?,
            thumbnails: get_thumbnails_dir()?,
        })
    }
}

struct PreparedImage {
    final_path: PathBuf,
    thumbnail_path: Option<PathBuf>,
    pending_source: Option<PathBuf>,
    pending_dir: Option<PathBuf>,
    moved_from_pending: bool,
}

impl PreparedImage {
    fn rollback(&self) -> Result<(), String> {
        if let Some(thumbnail) = &self.thumbnail_path {
            let _ = std::fs::remove_file(thumbnail);
        }
        if self.moved_from_pending {
            if let Some(source) = &self.pending_source {
                if let Err(error) = std::fs::rename(&self.final_path, source) {
                    std::fs::copy(&self.final_path, source).map_err(|copy_error| {
                        format!(
                            "Failed to restore pending image after save error: {}; fallback copy failed: {}",
                            error, copy_error
                        )
                    })?;
                    std::fs::remove_file(&self.final_path).map_err(|remove_error| {
                        format!(
                            "Restored pending image but failed to remove final copy: {}",
                            remove_error
                        )
                    })?;
                }
            }
        } else {
            let _ = std::fs::remove_file(&self.final_path);
        }
        Ok(())
    }

    fn finish(&self) {
        if !self.moved_from_pending {
            if let (Some(source), Some(pending_dir)) = (&self.pending_source, &self.pending_dir) {
                let _ =
                    crate::capture::image_lifecycle::cleanup_pending_image_in(source, pending_dir);
            }
        }
    }
}

fn prepare_image_for_save_in(
    source_path: &str,
    id: &str,
    dirs: &ImageStorageDirs,
) -> Result<PreparedImage, String> {
    let source = Path::new(source_path);
    if !source.is_file() {
        return Err(format!("Source image does not exist: {}", source_path));
    }
    let extension = source
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "png".to_string());
    let final_path = dirs.captures.join(format!("{}.{}", id, extension));
    let is_pending =
        crate::capture::image_lifecycle::is_owned_pending_image_in(source, &dirs.pending);
    let moved_from_pending = if is_pending {
        match std::fs::rename(source, &final_path) {
            Ok(_) => true,
            Err(_) => {
                std::fs::copy(source, &final_path)
                    .map_err(|error| format!("Failed to copy pending image: {}", error))?;
                false
            }
        }
    } else {
        std::fs::copy(source, &final_path)
            .map_err(|error| format!("Failed to copy image to captures: {}", error))?;
        false
    };
    let thumbnail_path = match generate_thumbnail_in(&final_path, id, &dirs.thumbnails) {
        Ok(path) => path,
        Err(error) => {
            let prepared = PreparedImage {
                final_path,
                thumbnail_path: None,
                pending_source: is_pending.then(|| source.to_path_buf()),
                pending_dir: is_pending.then(|| dirs.pending.clone()),
                moved_from_pending,
            };
            prepared
                .rollback()
                .map_err(|rollback| format!("{}; {}", error, rollback))?;
            return Err(error);
        }
    };
    Ok(PreparedImage {
        final_path,
        thumbnail_path: Some(thumbnail_path),
        pending_source: is_pending.then(|| source.to_path_buf()),
        pending_dir: is_pending.then(|| dirs.pending.clone()),
        moved_from_pending,
    })
}

fn prepare_image_for_save(source_path: &str, id: &str) -> Result<PreparedImage, String> {
    prepare_image_for_save_in(source_path, id, &ImageStorageDirs::production()?)
}

/// Internal auto-save function called directly from CaptureDetector.
/// Does not require Tauri State — takes a Database reference directly.
pub fn save_content_auto(
    db: &Arc<Database>,
    event: CaptureEvent,
) -> Result<CapturedContent, String> {
    save_content_auto_in(db, event, None)
}

/// How far back a new copy looks for pieces of the same passage.
const FRAGMENT_WINDOW_SECS: i64 = 180;

/// Saves a copy from the clipboard like `save_content_auto`, but folds overlapping pieces of the
/// same passage from the same app together, so re-selecting a sentence a few times keeps only the
/// most complete copy. A new piece of something saved moments ago just moves that item to the top
/// (reported as a duplicate); a new, fuller copy replaces the pieces saved before it.
pub fn save_clipboard_content(
    app: &tauri::AppHandle,
    db: &Arc<Database>,
    event: CaptureEvent,
) -> Result<CapturedContent, String> {
    use crate::capture::fragments::is_fragment_of;

    let text = match event.raw_text.as_deref() {
        Some(text) if event.content_type != "image" && event.content_type != "url" && detect_url(text).is_none() => {
            text.to_string()
        }
        _ => return save_content_auto(db, event),
    };
    let repo = crate::storage::repository::Repository::new(db.clone());
    let since = (Utc::now() - chrono::Duration::seconds(FRAGMENT_WINDOW_SECS)).to_rfc3339();
    let recent = repo
        .recent_texts_from_source(&event.source_app, &since)
        .unwrap_or_default();
    if let Some((id, _)) = recent.iter().find(|(_, saved)| is_fragment_of(&text, saved)) {
        let _ = repo.touch_captured_at(id);
        log::info!("Copy is a piece of recent capture {}, kept the fuller one", id);
        return Err("Duplicate content".to_string());
    }

    let content = save_content_auto(db, event)?;
    let removed: Vec<String> = recent
        .into_iter()
        .filter(|(_, saved)| is_fragment_of(saved, &text))
        .filter_map(|(id, _)| match repo.delete_content(&id) {
            Ok(()) => Some(id),
            Err(e) => {
                log::warn!("Failed to fold fragment {} into the new copy: {}", id, e);
                None
            }
        })
        .collect();
    if !removed.is_empty() {
        log::info!("Folded {} fragment(s) into {}", removed.len(), content.id);
        let _ = app.emit(
            "content:merged",
            serde_json::json!({ "kept": content.id, "removed": removed }),
        );
    }
    Ok(content)
}

/// The fingerprint a capture is stored under: the picture's bytes, the link, or the text.
pub fn event_hash(event: &CaptureEvent) -> Result<String, String> {
    if event.content_type == "image" {
        let path = event
            .image_path
            .as_deref()
            .ok_or_else(|| "Image capture has no source file".to_string())?;
        let bytes = std::fs::read(path)
            .map_err(|error| format!("Failed to read image for hashing: {}", error))?;
        return Ok(compute_hash(&bytes));
    }
    let text = event.raw_text.as_deref().unwrap_or("");
    Ok(match detect_url(text) {
        Some(url) => compute_hash(url.as_bytes()),
        None => compute_hash(text.as_bytes()),
    })
}

pub fn already_saved(db: &Arc<Database>, hash: &str) -> bool {
    crate::storage::repository::Repository::new(db.clone())
        .find_content_by_hash(hash)
        .is_ok_and(|found| found.is_some())
}

fn save_content_auto_in(
    db: &Arc<Database>,
    event: CaptureEvent,
    image_dirs: Option<&ImageStorageDirs>,
) -> Result<CapturedContent, String> {
    let now = Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();
    // Taken before creating any permanent files, so duplicates never produce an extra image or
    // thumbnail.
    let content_hash = event_hash(&event)?;

    // Detect content type and extract URL if applicable
    let (content_type, raw_text, image_path, detected_url) = match event.content_type.as_str() {
        "image" => (ContentType::Image, None, event.image_path, None),
        "url" => {
            let url = event.raw_text.as_deref().and_then(detect_url);
            (ContentType::Url, event.raw_text.clone(), None, url)
        }
        _ => {
            if let Some(ref text) = event.raw_text {
                if let Some(url) = detect_url(text) {
                    (ContentType::Url, event.raw_text.clone(), None, Some(url))
                } else {
                    (ContentType::Text, event.raw_text.clone(), None, None)
                }
            } else {
                (ContentType::Text, None, None, None)
            }
        }
    };

    let repo = crate::storage::repository::Repository::new(db.clone());
    if let Ok(Some(existing)) = repo.find_content_by_hash(&content_hash) {
        let _ = repo.touch_captured_at(&existing.id);
        if let Some(path) = image_path.as_deref() {
            if let Some(dirs) = image_dirs {
                let _ = crate::capture::image_lifecycle::cleanup_pending_image_in(
                    Path::new(path),
                    &dirs.pending,
                );
            } else {
                let _ = crate::capture::image_lifecycle::cleanup_pending_image(path);
            }
        }
        log::info!("Duplicate content detected, moved to top: {}", existing.id);
        return Err("Duplicate content".to_string());
    }

    let prepared_image = if content_type.as_str() == "image" {
        let source = image_path
            .as_deref()
            .ok_or_else(|| "Image capture has no source file".to_string())?;
        Some(match image_dirs {
            Some(dirs) => prepare_image_for_save_in(source, &id, dirs)?,
            None => prepare_image_for_save(source, &id)?,
        })
    } else {
        None
    };
    let final_image_path = prepared_image
        .as_ref()
        .map(|image| image.final_path.to_string_lossy().to_string());
    let thumbnail_path = prepared_image
        .as_ref()
        .and_then(|image| image.thumbnail_path.as_ref())
        .map(|path| path.to_string_lossy().to_string());

    let byte_size = if let Some(ref path) = final_image_path {
        std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0)
    } else {
        raw_text.as_ref().map(|t| t.len() as i64).unwrap_or(0)
    };

    // For URL content, use the clean detected URL (trimmed) as source_url
    let source_url = detected_url.clone();

    let content = CapturedContent {
        id: id.clone(),
        content_type,
        raw_text,
        image_path: final_image_path,
        thumbnail_path,
        source_app: event.source_app,
        source_bundle_id: None,
        source_url,
        user_note: None,
        captured_at: now.clone(),
        content_hash,
        byte_size,
        is_deleted: false,
        created_at: now.clone(),
        updated_at: now,
        digested_at: None,
        digest_action: None,
        summary: None,
        tags: None,
        digest: None,
        wiki_compile_hash: None,
        wiki_assessed_hash: None,
        clean_content: None,
        category: None,
    };

    if let Err(error) = repo.save_content(&content) {
        if let Some(image) = &prepared_image {
            image
                .rollback()
                .map_err(|rollback| format!("{}; {}", error, rollback))?;
        }
        return Err(error.to_string());
    }
    if let Some(image) = &prepared_image {
        image.finish();
    }

    log::info!(
        "Content auto-saved: {} (type={}, size={} bytes)",
        id,
        content.content_type.as_str(),
        content.byte_size
    );

    // Trigger auto-sync: export today's markdown if enabled
    {
        let db_clone = db.clone();
        let captured_date = content.captured_at[..10].to_string(); // "YYYY-MM-DD"
        std::thread::spawn(move || {
            let repo = crate::storage::repository::Repository::new(db_clone);
            // Check if auto-sync is enabled
            let enabled = repo
                .get_setting("datahub_export_enabled")
                .ok()
                .flatten()
                .unwrap_or_default()
                == "true";
            let auto_sync = repo
                .get_setting("datahub_auto_sync")
                .ok()
                .flatten()
                .unwrap_or_else(|| "true".to_string())
                == "true";
            if enabled && auto_sync {
                let export_dir = repo
                    .get_setting("datahub_export_dir")
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| {
                        dirs::document_dir()
                            .unwrap_or_else(|| std::path::PathBuf::from("~/Documents"))
                            .join("Xiaoyun")
                            .to_string_lossy()
                            .to_string()
                    });
                let export_path = std::path::Path::new(&export_dir);
                match crate::export::markdown::export_day(&captured_date, &repo, export_path) {
                    Ok(p) => log::info!("Auto-synced markdown: {}", p.display()),
                    Err(e) => log::error!("Auto-sync failed: {}", e),
                }
            }
        });
    }

    Ok(content)
}

#[tauri::command]
pub fn save_captured_content(
    state: State<'_, AppState>,
    event: CaptureEvent,
) -> Result<CapturedContent, String> {
    save_content_auto(&state.db, event)
}

#[tauri::command]
pub fn write_clipboard_text(text: String) -> Result<(), String> {
    crate::capture::clipboard::write_text_suppressed(&text)
}

/// Save content from the Spotlight window with a user note.
/// Called when user presses Enter in the Spotlight input.
///
/// Handles the race condition where the clipboard watcher may have already
/// saved the same content. In that case, we find the existing record and
/// just attach the user_note to it.
#[tauri::command]
pub fn save_spotlight_content(
    state: State<'_, AppState>,
    content_type: String,
    raw_text: Option<String>,
    image_path: Option<String>,
    source_app: String,
    user_note: String,
) -> Result<CapturedContent, String> {
    let repo = crate::storage::repository::Repository::new(state.db.clone());
    let spotlight_hash = if content_type == "image" {
        let path = image_path
            .as_deref()
            .ok_or_else(|| "Image capture has no source file".to_string())?;
        compute_hash(&std::fs::read(path).map_err(|e| e.to_string())?)
    } else if let Some(url) = raw_text.as_deref().and_then(detect_url) {
        compute_hash(url.as_bytes())
    } else {
        compute_hash(raw_text.as_deref().unwrap_or("").as_bytes())
    };

    let event = CaptureEvent {
        content_type,
        preview: raw_text
            .as_deref()
            .map(|t| t.chars().take(100).collect::<String>())
            .unwrap_or_default(),
        source_app,
        raw_text,
        image_path,
    };

    // Try saving — if duplicate, find the existing record instead
    let mut content = match save_content_auto(&state.db, event) {
        Ok(c) => c,
        Err(e) if e.contains("Duplicate content") => repo
            .find_content_by_hash(&spotlight_hash)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Content was deduplicated but could not be found".to_string())?,
        Err(e) => return Err(e),
    };

    // Attach user_note if provided
    let note = if user_note.trim().is_empty() {
        None
    } else {
        Some(user_note.trim().to_string())
    };

    if let Some(ref note_text) = note {
        repo.update_user_note(&content.id, note_text)
            .map_err(|e| format!("Failed to save user note: {}", e))?;
        content.user_note = Some(note_text.clone());
    }

    Ok(content)
}

// async: a plain command runs on the UI thread, and a folder import saves every file in turn.
#[tauri::command(async)]
pub fn import_markdown_files(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    entries: Vec<MarkdownImportEntry>,
) -> Result<MarkdownImportResult, String> {
    let mut result = MarkdownImportResult {
        imported: Vec::new(),
        skipped_duplicates: 0,
        skipped_invalid: 0,
        failed: Vec::new(),
    };

    for entry in entries {
        if !is_markdown_file(&entry.file_name) {
            result.skipped_invalid += 1;
            continue;
        }

        let Some(markdown) = normalize_imported_markdown(&entry.file_name, &entry.content) else {
            result.skipped_invalid += 1;
            continue;
        };

        let event = CaptureEvent {
            content_type: "text".to_string(),
            preview: markdown.chars().take(100).collect(),
            source_app: "Markdown 导入".to_string(),
            raw_text: Some(markdown.clone()),
            image_path: None,
        };

        match save_content_auto(&state.db, event) {
            Ok(content) => {
                spawn_summary_task(state.db.clone(), app.clone(), content.id.clone(), markdown);
                result.imported.push(content);
            }
            Err(e) if e.contains("Duplicate content") => {
                result.skipped_duplicates += 1;
            }
            Err(e) => {
                result.failed.push(format!("{}: {}", entry.file_name, e));
            }
        }
    }

    Ok(result)
}

#[tauri::command]
pub async fn import_content_files(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    entries: Vec<ContentImportEntry>,
) -> Result<ContentImportResult, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || import_content_files_blocking(app, db, entries))
        .await
        .map_err(|e| format!("Import task error: {}", e))?
}

fn import_content_files_blocking(
    app: tauri::AppHandle,
    db: Arc<Database>,
    entries: Vec<ContentImportEntry>,
) -> Result<ContentImportResult, String> {
    let mut result = ContentImportResult {
        imported: Vec::new(),
        skipped_duplicates: 0,
        skipped_invalid: 0,
        failed: Vec::new(),
    };

    for entry in entries {
        let kind = entry.kind.as_str();
        match kind {
            "markdown" => {
                if !is_markdown_file(&entry.file_name) {
                    result.skipped_invalid += 1;
                    continue;
                }

                let Some(text) = entry.text.as_deref() else {
                    result.skipped_invalid += 1;
                    continue;
                };
                let Some(markdown) = normalize_imported_markdown(&entry.file_name, text) else {
                    result.skipped_invalid += 1;
                    continue;
                };

                let event = CaptureEvent {
                    content_type: "text".to_string(),
                    preview: markdown.chars().take(100).collect(),
                    source_app: "导入内容".to_string(),
                    raw_text: Some(markdown.clone()),
                    image_path: None,
                };

                match save_content_auto(&db, event) {
                    Ok(content) => {
                        spawn_summary_task(db.clone(), app.clone(), content.id.clone(), markdown);
                        result.imported.push(content);
                    }
                    Err(e) if e.contains("Duplicate content") => {
                        result.skipped_duplicates += 1;
                    }
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                    }
                }
            }
            "text" => {
                if !is_text_file(&entry.file_name) {
                    result.skipped_invalid += 1;
                    continue;
                }

                let Some(text) = entry.text.as_deref() else {
                    result.skipped_invalid += 1;
                    continue;
                };
                let Some(normalized) = normalize_imported_text(&entry.file_name, text) else {
                    result.skipped_invalid += 1;
                    continue;
                };

                let event = CaptureEvent {
                    content_type: "text".to_string(),
                    preview: normalized.chars().take(100).collect(),
                    source_app: "导入内容".to_string(),
                    raw_text: Some(normalized.clone()),
                    image_path: None,
                };

                match save_content_auto(&db, event) {
                    Ok(content) => {
                        spawn_summary_task(db.clone(), app.clone(), content.id.clone(), normalized);
                        result.imported.push(content);
                    }
                    Err(e) if e.contains("Duplicate content") => {
                        result.skipped_duplicates += 1;
                    }
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                    }
                }
            }
            "image" => {
                if !is_supported_image_file(&entry.file_name) {
                    result.skipped_invalid += 1;
                    continue;
                }

                let Some(data_base64) = entry.data_base64.as_deref() else {
                    result.skipped_invalid += 1;
                    continue;
                };

                let temp_path = match write_imported_image_temp(&entry.file_name, data_base64) {
                    Ok(path) => path,
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                        continue;
                    }
                };
                let temp_path_str = temp_path.to_string_lossy().to_string();
                let event = CaptureEvent {
                    content_type: "image".to_string(),
                    preview: title_from_filename(&entry.file_name, "Imported Image"),
                    source_app: "导入内容".to_string(),
                    raw_text: None,
                    image_path: Some(temp_path_str),
                };

                match save_content_auto(&db, event) {
                    Ok(content) => {
                        spawn_auto_ocr(&app, &db, &content);
                        result.imported.push(content);
                    }
                    Err(e) if e.contains("Duplicate content") => {
                        result.skipped_duplicates += 1;
                    }
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                    }
                }

                if let Err(e) = std::fs::remove_file(&temp_path) {
                    log::warn!(
                        "Failed to clean imported image temp file {}: {}",
                        temp_path.display(),
                        e
                    );
                }
            }
            "document" => {
                if !is_supported_document_file(&entry.file_name) {
                    result.skipped_invalid += 1;
                    continue;
                }

                let Some(data_base64) = entry.data_base64.as_deref() else {
                    result.skipped_invalid += 1;
                    continue;
                };

                let temp_path = match write_imported_document_temp(&entry.file_name, data_base64) {
                    Ok(path) => path,
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                        continue;
                    }
                };

                let is_pdf = is_pdf_file(&entry.file_name);
                let markdown = match convert_document_with_markitdown(&app, &temp_path) {
                    Ok(markdown) => {
                        if is_pdf && looks_like_cid_garbled_pdf_text(&markdown) {
                            log::warn!(
                                "MarkItDown produced CID-garbled PDF text for {}, falling back to OCR",
                                entry.file_name
                            );
                            match convert_pdf_with_ocr(&temp_path) {
                                Ok(ocr_text) => {
                                    normalize_imported_text(&entry.file_name, &ocr_text)
                                }
                                Err(e) => {
                                    result.failed.push(format!(
                                        "{}: PDF 文本层乱码，OCR 兜底也失败: {}",
                                        entry.file_name, e
                                    ));
                                    if let Err(cleanup_err) = std::fs::remove_file(&temp_path) {
                                        log::warn!(
                                            "Failed to clean imported document temp file {}: {}",
                                            temp_path.display(),
                                            cleanup_err
                                        );
                                    }
                                    continue;
                                }
                            }
                        } else {
                            normalize_imported_markdown(&entry.file_name, &markdown)
                        }
                    }
                    Err(e) => {
                        if is_pdf {
                            log::warn!(
                                "MarkItDown failed for {}, trying OCR fallback: {}",
                                entry.file_name,
                                e
                            );
                            match convert_pdf_with_ocr(&temp_path) {
                                Ok(ocr_text) => {
                                    normalize_imported_text(&entry.file_name, &ocr_text)
                                }
                                Err(ocr_err) => {
                                    result.failed.push(format!(
                                        "{}: MarkItDown 转换失败: {}; OCR 兜底失败: {}",
                                        entry.file_name, e, ocr_err
                                    ));
                                    if let Err(cleanup_err) = std::fs::remove_file(&temp_path) {
                                        log::warn!(
                                            "Failed to clean imported document temp file {}: {}",
                                            temp_path.display(),
                                            cleanup_err
                                        );
                                    }
                                    continue;
                                }
                            }
                        } else {
                            result.failed.push(format!("{}: {}", entry.file_name, e));
                            if let Err(cleanup_err) = std::fs::remove_file(&temp_path) {
                                log::warn!(
                                    "Failed to clean imported document temp file {}: {}",
                                    temp_path.display(),
                                    cleanup_err
                                );
                            }
                            continue;
                        }
                    }
                };

                let Some(markdown) = markdown else {
                    result.skipped_invalid += 1;
                    if let Err(e) = std::fs::remove_file(&temp_path) {
                        log::warn!(
                            "Failed to clean imported document temp file {}: {}",
                            temp_path.display(),
                            e
                        );
                    }
                    continue;
                };

                let event = CaptureEvent {
                    content_type: "text".to_string(),
                    preview: markdown.chars().take(100).collect(),
                    source_app: "导入内容".to_string(),
                    raw_text: Some(markdown.clone()),
                    image_path: None,
                };

                match save_content_auto(&db, event) {
                    Ok(content) => {
                        spawn_summary_task(db.clone(), app.clone(), content.id.clone(), markdown);
                        result.imported.push(content);
                    }
                    Err(e) if e.contains("Duplicate content") => {
                        result.skipped_duplicates += 1;
                    }
                    Err(e) => {
                        result.failed.push(format!("{}: {}", entry.file_name, e));
                    }
                }

                if let Err(e) = std::fs::remove_file(&temp_path) {
                    log::warn!(
                        "Failed to clean imported document temp file {}: {}",
                        temp_path.display(),
                        e
                    );
                }
            }
            _ => {
                result.skipped_invalid += 1;
            }
        }
    }

    Ok(result)
}

#[tauri::command]
pub fn import_urls(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    entries: Vec<UrlImportEntry>,
    job_id: Option<String>,
) -> Result<UrlImportQueuedResult, String> {
    let total = entries.len();
    validate_url_import_count(total)?;
    let job_id = job_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let worker_job_id = job_id.clone();
    let error_job_id = job_id.clone();
    let worker_app = app.clone();
    let error_app = app.clone();
    let fetch_app = app;
    let db = state.db.clone();
    let worker_db = db.clone();
    let fetch_db = db;

    tauri::async_runtime::spawn(async move {
        match tokio::task::spawn_blocking(move || {
            run_url_import(worker_app, worker_db, entries, worker_job_id)
        })
        .await
        {
            Ok(imported_contents) => {
                for content in imported_contents {
                    let Some((content_id, url)) = auto_url_fetch_target(&content) else {
                        continue;
                    };
                    queue_auto_url_fetch(fetch_app.clone(), fetch_db.clone(), content_id, url)
                        .await;
                }
            }
            Err(error) => {
                log::error!("Bulk URL import task failed: {}", error);
                let _ = error_app.emit(
                    "content:url-import-progress",
                    UrlImportProgressEvent {
                        job_id: error_job_id,
                        total,
                        processed: total,
                        imported: 0,
                        skipped_duplicates: 0,
                        skipped_invalid: 0,
                        failed: 1,
                        imported_ids: Vec::new(),
                        first_failure: Some(format!("Bulk URL import task failed: {}", error)),
                        done: true,
                    },
                );
            }
        }
    });

    Ok(UrlImportQueuedResult {
        job_id,
        total,
        batch_size: URL_IMPORT_BATCH_SIZE,
    })
}

fn run_url_import(
    app: tauri::AppHandle,
    db: Arc<Database>,
    entries: Vec<UrlImportEntry>,
    job_id: String,
) -> Vec<CapturedContent> {
    let total = entries.len();
    let prepared = prepare_url_import(&entries);
    let mut processed = prepared.skipped_duplicates + prepared.skipped_invalid;
    let mut imported = 0usize;
    let mut skipped_duplicates = prepared.skipped_duplicates;
    let skipped_invalid = prepared.skipped_invalid;
    let mut failed = 0usize;
    let mut first_failure = None;
    let mut imported_contents = Vec::new();

    if prepared.urls.is_empty() {
        let _ = app.emit(
            "content:url-import-progress",
            UrlImportProgressEvent {
                job_id,
                total,
                processed,
                imported,
                skipped_duplicates,
                skipped_invalid,
                failed,
                imported_ids: Vec::new(),
                first_failure,
                done: true,
            },
        );
        return imported_contents;
    }

    for batch in prepared.urls.chunks(URL_IMPORT_BATCH_SIZE) {
        let mut imported_ids = Vec::new();

        for url in batch {
            let event = CaptureEvent {
                content_type: "url".to_string(),
                preview: url.chars().take(100).collect(),
                source_app: "URL 批量导入".to_string(),
                raw_text: Some(url.clone()),
                image_path: None,
            };

            match save_content_auto(&db, event) {
                Ok(content) => {
                    imported_ids.push(content.id.clone());
                    imported_contents.push(content);
                    imported += 1;
                }
                Err(error) if error.contains("Duplicate content") => {
                    skipped_duplicates += 1;
                }
                Err(error) => {
                    failed += 1;
                    if first_failure.is_none() {
                        first_failure = Some(format!("{}: {}", url, error));
                    }
                }
            }

            processed += 1;
        }

        let _ = app.emit(
            "content:url-import-progress",
            UrlImportProgressEvent {
                job_id: job_id.clone(),
                total,
                processed,
                imported,
                skipped_duplicates,
                skipped_invalid,
                failed,
                imported_ids,
                first_failure: first_failure.clone(),
                done: processed >= total,
            },
        );
    }

    imported_contents
}

/// Find the most recently captured content item (used as fallback when
/// spotlight save hits a duplicate from the clipboard watcher).
fn suppress_reopen_temporarily(app: &tauri::AppHandle, duration: Duration) {
    let suppress_arc = app.state::<AppState>().suppress_reopen_until.clone();
    if let Ok(mut guard) = suppress_arc.lock() {
        *guard = Some(Instant::now() + duration);
    };
}

/// Takes the stored pending capture and deletes its temporary image (unless it is `keep_path`).
/// With `pending_id`, only that capture is taken: a newer copy that arrived while the bubble was
/// busy stays stored for a bubble of its own.
fn cleanup_stored_pending_capture(
    state: &State<'_, AppState>,
    keep_path: Option<&str>,
    pending_id: Option<u64>,
) {
    let pending = state.pending_capture.lock().ok().and_then(|mut value| {
        let stored = value.as_ref().and_then(|v| v.get("pending_id")).and_then(|v| v.as_u64());
        match (pending_id, stored) {
            (Some(mine), Some(stored)) if mine != stored => None,
            _ => value.take(),
        }
    });
    if let Some(path) = pending
        .as_ref()
        .and_then(|value| value.get("image_path"))
        .and_then(|value| value.as_str())
    {
        if Some(path) != keep_path {
            let _ = crate::capture::image_lifecycle::cleanup_pending_image(path);
        }
    }
}

/// Called by the floating bubble when user confirms saving the captured content.
/// Receives the same JSON data that was originally sent as `capture:pending`.
#[tauri::command]
pub fn confirm_capture(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    content_type: String,
    preview: String,
    source_app: String,
    raw_text: Option<String>,
    image_path: Option<String>,
    user_note: Option<String>,
    pending_id: Option<u64>,
) -> Result<CapturedContent, String> {
    // NOTE: Do NOT close the bubble window here.
    // The frontend shows a green checkmark animation for 1.5s before closing itself.
    suppress_reopen_temporarily(&app, Duration::from_secs(5));
    cleanup_stored_pending_capture(&state, image_path.as_deref(), pending_id);

    let event = CaptureEvent {
        content_type,
        preview,
        source_app,
        raw_text,
        image_path,
    };
    save_capture(&app, event, user_note)
}

/// Saves a capture the user asked for and starts its follow-up work (text recognition, reading the
/// link, the AI summary).
pub fn save_capture(
    app: &tauri::AppHandle,
    event: CaptureEvent,
    user_note: Option<String>,
) -> Result<CapturedContent, String> {
    let db = app.state::<AppState>().db.clone();
    let mut content = match save_clipboard_content(app, &db, event) {
        Ok(c) => c,
        Err(e) if e.contains("Duplicate content") => {
            // Content was moved to top, emit refresh event
            let _ = app.emit(
                "content:url-fetched",
                serde_json::json!({"id": "", "reorder": true}),
            );
            return Err("Moved to top".to_string());
        }
        Err(e) => return Err(e),
    };

    // Attach user note if provided
    if let Some(ref note) = user_note {
        let note = note.trim();
        if !note.is_empty() {
            let repo = crate::storage::repository::Repository::new(db.clone());
            if let Err(e) = repo.update_user_note(&content.id, note) {
                log::error!("Failed to save user note: {}", e);
            } else {
                content.user_note = Some(note.to_string());
                log::info!("User note saved for {}: {}", content.id, note);
            }
        }
    }

    if crate::capture::recent::set_saved(&content.content_hash, true) {
        crate::tray::refresh(app);
    }

    // Auto-OCR for image content
    spawn_auto_ocr(app, &db, &content);

    // Auto-fetch for URL content
    spawn_auto_url_fetch(app, &db, &content);

    // AI summary for text content (images get it after OCR, URLs after fetch)
    if content.content_type.as_str() == "text" {
        if let Some(ref text) = content.raw_text {
            spawn_summary_task(
                db.clone(),
                app.clone(),
                content.id.clone(),
                text.clone(),
            );
        }
    }

    Ok(content)
}

/// Get multiple content items by their IDs. Used by radar detail view.
#[tauri::command]
pub fn get_contents_by_ids(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<Vec<CapturedContent>, String> {
    let repo = crate::storage::repository::Repository::new(state.db.clone());
    let mut results = Vec::new();
    for id in &ids {
        match repo.get_content_by_id(id) {
            Ok(Some(content)) => results.push(content),
            Ok(None) => {} // skip missing
            Err(e) => log::warn!("Failed to get content {}: {}", id, e),
        }
    }
    Ok(results)
}

/// Called by the bubble window to retrieve the latest pending capture.
/// Returns the pending data and clears it from state.
#[tauri::command]
pub fn get_pending_capture(
    state: State<'_, AppState>,
) -> Result<Option<serde_json::Value>, String> {
    let data = state
        .pending_capture
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .take();
    Ok(data)
}

/// Called by the floating bubble when countdown expires (user didn't confirm).
/// Cleans up temporary image file if one was created.
#[tauri::command]
pub fn dismiss_capture(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    image_path: Option<String>,
    pending_id: Option<u64>,
) -> Result<(), String> {
    suppress_reopen_temporarily(&app, Duration::from_secs(5));

    cleanup_stored_pending_capture(&state, None, pending_id);
    if let Some(ref path) = image_path {
        if let Err(error) = crate::capture::image_lifecycle::cleanup_pending_image(path) {
            log::debug!("Dismiss skipped non-pending image: {}", error);
        }
    }
    // The round bubble fades out and then looks for a waiting copy itself.
    if crate::capture::bubble_window::retire(&app) {
        return Ok(());
    }
    // Hide bubble window from Rust side (backup)
    hide_bubble_window(&app);
    // A copy made while this bubble was busy is still waiting: it gets a bubble of its own.
    let waiting = state.pending_capture.lock().map(|pending| pending.is_some()).unwrap_or(false);
    if waiting {
        log::info!("A newer capture is still pending; showing a bubble for it");
        crate::capture::detector::schedule_bubble_window(&app);
    }
    Ok(())
}

/// Clean up an image replaced by a newer pending clipboard capture.
#[tauri::command]
pub fn cleanup_pending_capture(image_path: Option<String>) -> Result<(), String> {
    if let Some(path) = image_path {
        crate::capture::image_lifecycle::cleanup_pending_image(&path)?;
    }
    Ok(())
}

/// Layout for the football bubble: field window size, usable work area and the
/// cursor position when the capture arrived (all in the field window's logical
/// coordinates). Returns `None` while the classic bubble style is in use.
#[tauri::command]
pub fn get_football_layout(
    state: State<'_, AppState>,
) -> Result<Option<serde_json::Value>, String> {
    let layout = state
        .football_layout
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .clone();
    Ok(layout)
}

/// Called by the football field once the ball is drawn: moves the small input
/// window onto the ball (field coordinates) and shows it without stealing focus.
#[tauri::command]
pub fn show_football_ball(app: tauri::AppHandle, x: f64, y: f64, size: f64) -> Result<(), String> {
    crate::capture::detector::show_football_ball_window(&app, x, y, size)
}

/// Retry fetching URL content for a given content ID.
/// Called from frontend when a URL read has failed.
fn has_successful_url_body(raw_text: Option<&str>, source_url: &str) -> bool {
    raw_text.is_some_and(|raw_text| {
        let raw_text = raw_text.trim();
        !raw_text.is_empty() && raw_text != source_url.trim() && !raw_text.starts_with("[读取失败]")
    })
}

#[tauri::command]
pub async fn retry_url_fetch(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    content_id: String,
) -> Result<(), String> {
    let db = state.db.clone();
    let repo = crate::storage::repository::Repository::new(db.clone());

    // Find the content record and get its source_url
    let content = repo
        .get_content_by_id(&content_id)
        .map_err(|e| format!("DB error: {}", e))?
        .ok_or_else(|| "Content not found".to_string())?;

    let url = content
        .source_url
        .ok_or_else(|| "No source URL for this content".to_string())?;

    log::info!("Retrying URL fetch for {} (url={})", content_id, url);

    // Spawn async fetch task
    tauri::async_runtime::spawn(async move {
        let _permit = match URL_FETCH_SEMAPHORE.acquire().await {
            Ok(permit) => permit,
            Err(error) => {
                log::error!(
                    "URL fetch semaphore closed for retry {}: {}",
                    content_id,
                    error
                );
                return;
            }
        };
        let repo = crate::storage::repository::Repository::new(db.clone());
        let reader = crate::capture::url_reader::UrlReader::with_options(
            app.clone(),
            repo.get_setting("use_jina_reader")
                .ok()
                .flatten()
                .as_deref()
                != Some("false"),
            repo.get_setting("translate_foreign_content")
                .ok()
                .flatten()
                .as_deref()
                != Some("false"),
        );
        let locale = crate::locale::resolve_locale(&db);
        match reader.fetch_content(&url, &locale).await {
            Ok(result) => {
                let db_for_summary = db.clone();
                let repo = crate::storage::repository::Repository::new(db);
                if let Err(e) = repo.update_content_for_url(&content_id, &result.content, &url) {
                    let error_message = format!("Failed to save fetched content: {}", e);
                    log::error!("{}", error_message);
                    let _ = app.emit(
                        "content:url-fetched",
                        serde_json::json!({
                            "id": content_id,
                            "failed": true,
                            "error": error_message,
                        }),
                    );
                } else {
                    log::info!(
                        "URL retry succeeded for {}: {} chars",
                        content_id,
                        result.content.len()
                    );
                    spawn_summary_task(
                        db_for_summary.clone(),
                        app.clone(),
                        content_id.clone(),
                        result.content.clone(),
                    );
                    spawn_clean_content_task(
                        db_for_summary,
                        app.clone(),
                        content_id.clone(),
                        result.content.clone(),
                    );
                    let _ = app.emit(
                        "content:url-fetched",
                        serde_json::json!({
                            "id": content_id,
                            "title": result.title,
                            "content_length": result.content.len(),
                        }),
                    );
                }
            }
            Err(e) => {
                log::error!("URL retry failed for {}: {}", content_id, e);
                let repo = crate::storage::repository::Repository::new(db);
                let error_message = e.to_string();
                let should_store_failure = match repo.get_content_by_id(&content_id) {
                    Ok(Some(current)) => {
                        !has_successful_url_body(current.raw_text.as_deref(), &url)
                    }
                    Ok(None) => false,
                    Err(error) => {
                        log::error!(
                            "Failed to check current URL content after retry error: {}",
                            error
                        );
                        false
                    }
                };
                if should_store_failure {
                    let fail_msg = format!("[读取失败] {}\n\n原始链接: {}", error_message, url);
                    let _ = repo.update_content_for_url(&content_id, &fail_msg, &url);
                }
                let _ = app.emit(
                    "content:url-fetched",
                    serde_json::json!({
                        "id": content_id,
                        "failed": true,
                        "error": error_message,
                    }),
                );
            }
        }
    });

    Ok(())
}

/// Run OCR on an image content item using macOS Vision framework.
/// Saves the recognized text to raw_text and returns it.
#[tauri::command]
pub async fn ocr_image(state: State<'_, AppState>, content_id: String) -> Result<String, String> {
    let db = state.db.clone();
    let repo = crate::storage::repository::Repository::new(db.clone());

    // Find the content record
    let content = repo
        .get_content_by_id(&content_id)
        .map_err(|e| format!("DB error: {}", e))?
        .ok_or_else(|| "Content not found".to_string())?;

    let image_path = content
        .image_path
        .ok_or_else(|| "No image path for this content".to_string())?;

    log::info!(
        "[OCR] Starting OCR for {} (path={})",
        content_id,
        image_path
    );

    // Run OCR in a blocking thread (Swift process is synchronous)
    let path_clone = image_path.clone();
    let text =
        tokio::task::spawn_blocking(move || crate::capture::ocr::recognize_text(&path_clone))
            .await
            .map_err(|e| format!("OCR task error: {}", e))?
            .map_err(|e| format!("OCR failed: {}", e))?;

    // Save OCR text to database
    repo.update_raw_text(&content_id, &text)
        .map_err(|e| format!("Failed to save OCR text: {}", e))?;

    log::info!("[OCR] Saved {} chars for {}", text.len(), content_id);
    Ok(text)
}

/// Spawn auto-OCR for image content in the background.
fn spawn_auto_ocr(app: &tauri::AppHandle, db: &Arc<Database>, content: &CapturedContent) {
    if content.content_type.as_str() != "image" {
        return;
    }
    // Skip if already has text (OCR already done)
    if content
        .raw_text
        .as_ref()
        .map(|t| !t.is_empty())
        .unwrap_or(false)
    {
        return;
    }
    let image_path = match &content.image_path {
        Some(p) => p.clone(),
        None => return,
    };

    let content_id = content.id.clone();
    let db_clone = db.clone();
    let app_clone = app.clone();

    tauri::async_runtime::spawn(async move {
        log::info!("[OCR] Auto-OCR starting for {}", content_id);
        match tokio::task::spawn_blocking({
            let path = image_path.clone();
            move || crate::capture::ocr::recognize_text(&path)
        })
        .await
        {
            Ok(Ok(text)) => {
                let db_for_summary = db_clone.clone();
                let repo = crate::storage::repository::Repository::new(db_clone);
                if let Err(e) = repo.update_raw_text(&content_id, &text) {
                    log::error!("[OCR] Failed to save: {}", e);
                } else {
                    log::info!(
                        "[OCR] Auto-OCR done for {}: {} chars",
                        content_id,
                        text.len()
                    );
                    spawn_summary_task(
                        db_for_summary,
                        app_clone.clone(),
                        content_id.clone(),
                        text.clone(),
                    );
                    let _ = app_clone.emit(
                        "content:ocr-done",
                        serde_json::json!({
                            "id": content_id,
                            "text_length": text.len(),
                        }),
                    );
                }
            }
            Ok(Err(e)) => {
                log::info!("[OCR] No text found in {}: {}", content_id, e);
            }
            Err(e) => {
                log::error!("[OCR] Task failed for {}: {}", content_id, e);
            }
        }
    });
}

/// Spawn auto URL fetch for URL content in the background.
fn spawn_auto_url_fetch(app: &tauri::AppHandle, db: &Arc<Database>, content: &CapturedContent) {
    let Some((content_id, url)) = auto_url_fetch_target(content) else {
        return;
    };

    let app = app.clone();
    let db = db.clone();
    tauri::async_runtime::spawn(async move {
        queue_auto_url_fetch(app, db, content_id, url).await;
    });
}

fn auto_url_fetch_target(content: &CapturedContent) -> Option<(String, String)> {
    if content.content_type.as_str() != "url" {
        return None;
    }
    let url = content.source_url.clone()?;
    // Skip if already fetched
    let needs_fetch = content
        .raw_text
        .as_ref()
        .map(|text| text.is_empty() || text.as_str() == url)
        .unwrap_or(true);
    if !needs_fetch {
        return None;
    }

    Some((content.id.clone(), url))
}

async fn queue_auto_url_fetch(
    app: tauri::AppHandle,
    db: Arc<Database>,
    content_id: String,
    url: String,
) {
    log::info!("Queueing URL fetch for {} (url={})", content_id, url);
    let permit = match URL_FETCH_SEMAPHORE.acquire().await {
        Ok(permit) => permit,
        Err(error) => {
            log::error!("URL fetch semaphore closed for {}: {}", content_id, error);
            return;
        }
    };

    tauri::async_runtime::spawn(async move {
        let _permit = permit;
        let repo = crate::storage::repository::Repository::new(db.clone());
        let reader = crate::capture::url_reader::UrlReader::with_options(
            app.clone(),
            repo.get_setting("use_jina_reader")
                .ok()
                .flatten()
                .as_deref()
                != Some("false"),
            repo.get_setting("translate_foreign_content")
                .ok()
                .flatten()
                .as_deref()
                != Some("false"),
        );
        let locale = crate::locale::resolve_locale(&db);
        match reader.fetch_content(&url, &locale).await {
            Ok(result) => {
                let db_for_summary = db.clone();
                let repo = crate::storage::repository::Repository::new(db);
                if let Err(e) = repo.update_content_for_url(&content_id, &result.content, &url) {
                    log::error!("Failed to update URL content: {}", e);
                } else {
                    log::info!(
                        "URL fetched for {}: {} chars",
                        content_id,
                        result.content.len()
                    );
                    spawn_summary_task(
                        db_for_summary.clone(),
                        app.clone(),
                        content_id.clone(),
                        result.content.clone(),
                    );
                    // Trigger AI content cleaning (independent from summary)
                    spawn_clean_content_task(
                        db_for_summary,
                        app.clone(),
                        content_id.clone(),
                        result.content.clone(),
                    );
                    let _ = app.emit(
                        "content:url-fetched",
                        serde_json::json!({
                            "id": content_id,
                            "title": result.title,
                            "content_length": result.content.len(),
                        }),
                    );
                }
            }
            Err(e) => {
                log::error!("URL fetch failed for {}: {}", content_id, e);
                let repo = crate::storage::repository::Repository::new(db);
                let fail_msg = format!("[读取失败] {}\n\n原始链接: {}", e, url);
                let _ = repo.update_content_for_url(&content_id, &fail_msg, &url);
                let _ = app.emit(
                    "content:url-fetched",
                    serde_json::json!({ "id": content_id, "failed": true }),
                );
            }
        }
    });
}

/// Spawn an async task to generate an AI summary for a content item.
/// Silently skips if no API key configured or text too short.
pub fn spawn_summary_task(
    db: Arc<Database>,
    app: tauri::AppHandle,
    content_id: String,
    text: String,
) {
    // At least 50 real characters to be worth summarizing. `str::len()`
    // counts bytes, so short Chinese chat messages can otherwise slip through.
    let char_count = summary_char_count(&text);
    if char_count < MIN_SUMMARY_CHARS {
        log::info!(
            "[SUMMARY] skip {} — text too short ({} chars)",
            content_id,
            char_count
        );
        return;
    }
    log::info!("[SUMMARY] spawn for {} ({} chars)", content_id, text.len());
    tauri::async_runtime::spawn(async move {
        log::info!("[SUMMARY] task started for {}", content_id);
        let repo = crate::storage::repository::Repository::new(db.clone());

        // Helper: trigger wiki auto-compile after summary is saved
        let maybe_wiki_compile = |db_ref: std::sync::Arc<crate::storage::database::Database>,
                                  cid: String| {
            let wiki_auto = crate::features::KNOWLEDGE_AND_INSIGHTS && crate::storage::repository::Repository::new(db_ref.clone())
                .get_setting("wiki_auto_compile")
                .ok()
                .flatten()
                .unwrap_or_else(|| "true".to_string())
                == "true";
            if wiki_auto {
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    if let Err(e) = crate::ai::wiki_engine::auto_compile(db_ref, &cid).await {
                        log::warn!("Wiki auto-compile failed for {}: {}", cid, e);
                    }
                });
            }
        };

        let provider_str = repo
            .get_setting("ai_provider")
            .ok()
            .flatten()
            .unwrap_or_else(|| "anthropic".to_string());

        // Load per-provider API key, fall back to legacy key
        let provider_key = format!("ai_api_key_{}", provider_str);
        let api_key = repo
            .get_setting(&provider_key)
            .ok()
            .flatten()
            .or_else(|| repo.get_setting("ai_api_key").ok().flatten())
            .unwrap_or_default();

        let model = repo
            .get_setting("ai_model")
            .ok()
            .flatten()
            .unwrap_or_else(|| "claude-sonnet-4-6".to_string());

        // Resolve locale for summary language
        let locale = crate::locale::resolve_locale(&db);

        // Existing categories steer the AI toward reusing them — categories
        // should grow organically but slowly (new ones only when nothing fits).
        let existing_categories = repo.get_distinct_categories().unwrap_or_default();
        let category_instruction = if crate::locale::is_english(&locale) {
            if existing_categories.is_empty() {
                "No categories exist yet — create the first one.".to_string()
            } else {
                format!(
                    "Existing categories: {}. STRONGLY prefer one of these; only create a new category if none of them fits.",
                    existing_categories.join(", ")
                )
            }
        } else if existing_categories.is_empty() {
            "目前还没有任何类目，请为这条内容新建第一个类目。".to_string()
        } else {
            format!(
                "已有类目：{}。必须优先从已有类目中选一个；只有都明显不合适时，才新建类目。",
                existing_categories.join("、")
            )
        };

        // Send full content to AI (up to 5000 chars, covers most articles)
        let content_for_ai: String = text.chars().take(5000).collect();
        let prompt = if crate::locale::is_english(&locale) {
            format!(
                "Read the following content and return JSON with four fields:\n\
                 1. \"tags\": 2-3 specific tags. Each tag MUST contain concrete nouns from the text (names of people, companies, products, methods, technical terms, etc.).\n\
                    Format: \"Concrete noun + core point\", so the reader instantly knows what the content is about.\n\
                    Bad tags: \"startup mindset\", \"product design\", \"AI apps\", \"investment methods\" (no concrete nouns, too generic)\n\
                    Never introduce names, companies, products, or claims that do not appear in the content.\n\
                    Each tag 2-6 words in English (keep proper nouns in original form)\n\
                 2. \"summary\": Plain-English explanation of what this content is about (English, under 40 words).\n\
                    Like a one-line pitch a friend would send when sharing an article, so the reader knows whether to click.\n\
                    Do not add facts, examples, companies, or context that are not present in the content.\n\
                    Avoid formal or academic language — write like you're talking to a friend.\n\
                 3. \"digest\": Core takeaways from the content (English, 80-120 words).\n\
                    Like a smart friend telling you the key points after reading it for you.\n\
                    Structure it: core point first, then key evidence or examples, then conclusion.\n\
                    Don't use phrases like \"the article\" or \"the author\" — speak about the content directly.\n\
                 4. \"category\": The category (notebook) this content belongs to. {}\n\
                    Category names must be broad and stable (1-3 words), like notebook titles: \"AI Tools\", \"Trading\", \"Health\". Never invent narrow one-off categories.\n\
                 If the content is just a short conversation, status update, or does not contain a clear standalone idea, return {{\"tags\":[],\"summary\":\"\",\"digest\":\"\",\"category\":\"\"}}.\n\
                 Regardless of the source language, write all fields in English (keep proper nouns in original form). Return JSON only.\n\
                 \n\n{}",
                category_instruction,
                content_for_ai
            )
        } else {
            format!(
                "通读以下全文，返回JSON格式，包含四个字段：\n\
                 1. \"tags\": 2-3个具体标签，必须包含文中的具体名词（人名、公司名、产品名、方法名、术语等）。\n\
                    标签格式：\"具体名词+核心观点\"，让人一看就知道这篇讲了什么。\n\
                    差的标签：\"创业思维\"、\"产品设计\"、\"AI应用\"、\"投资方法\"（没有具体名词，太泛）\n\
                    不要引入原文没有出现的人名、公司名、产品名、术语或观点。\n\
                    每个标签4-12个字，用中文简体（专有名词保留原文）\n\
                 2. \"summary\": 用大白话说这篇内容讲了什么（中文简体，不超过80字）。\n\
                    像朋友转发文章时附的一句话，让人一看就知道要不要点开。\n\
                    不要补充原文没有的信息、例子、公司名或背景。\n\
                    不要用书面语、不要用\"探讨\"\"阐述\"\"倡导\"这类词，就正常说话。\n\
                 3. \"digest\": 这篇内容的核心要点总结（中文简体，150-200字）。\n\
                    像一个聪明的朋友帮你读完后告诉你重点。\n\
                    要有结构感：先说核心观点，再说关键论据或例子，最后说结论。\n\
                    不要用\"本文\"\"作者\"这种书面词，直接说内容本身。\n\
                 4. \"category\": 这条内容归属的类目（像笔记本的名字）。{}\n\
                    类目名要宽泛、稳定，2-6个字，例如\"AI 工具\"\"交易投资\"\"健康\"，不要发明只用一次的细碎类目。\n\
                 如果内容只是短对话、状态更新，或者没有明确独立观点，返回 {{\"tags\":[],\"summary\":\"\",\"digest\":\"\",\"category\":\"\"}}。\n\
                 无论原文是什么语言，都必须用中文简体（专有名词保留原文）。只返回JSON。\n\
                 \n\n{}",
                category_instruction,
                content_for_ai
            )
        };

        // Try Codex OAuth first if provider is openai
        if provider_str == "openai" {
            if let Some(result) = crate::ai::attention_analyzer::try_codex_call(
                db.clone(),
                "You are an AI assistant that analyzes content and returns JSON.",
                &prompt,
                0.5,
                false, // summary, not deep analysis
            )
            .await
            {
                match result {
                    Ok(raw) => {
                        log::info!("Codex OAuth summary generated for {}", content_id);
                        let (summary, tags, digest, category) = extract_summary_tags_digest(&raw);
                        if !summary.is_empty() {
                            let tags_str = tags.join(",");
                            let _ = repo.update_summary_and_tags(
                                &content_id,
                                &summary,
                                &tags_str,
                                &digest,
                                &category,
                            );
                            let _ = app.emit("content-summary-ready", &content_id);
                            maybe_wiki_compile(db.clone(), content_id.clone());
                            log::info!(
                                "Summary generated for {}: [{}] {}",
                                content_id,
                                tags_str,
                                summary
                            );
                        }
                        return;
                    }
                    Err(e) => {
                        log::warn!("Codex OAuth failed, falling back to API Key: {}", e);
                        // Fall through to API key path below
                    }
                }
            }
        }

        // Try Gemini OAuth if provider is google
        if provider_str == "google" {
            if let Some(result) = crate::ai::attention_analyzer::try_gemini_call(
                db.clone(),
                "",
                &prompt,
                0.5,
                false, // summary, not deep analysis
            )
            .await
            {
                match result {
                    Ok(raw) => {
                        log::info!("Gemini OAuth summary generated for {}", content_id);
                        let (summary, tags, digest, category) = extract_summary_tags_digest(&raw);
                        if !summary.is_empty() {
                            let tags_str = tags.join(",");
                            let _ = repo.update_summary_and_tags(
                                &content_id,
                                &summary,
                                &tags_str,
                                &digest,
                                &category,
                            );
                            let _ = app.emit("content-summary-ready", &content_id);
                            maybe_wiki_compile(db.clone(), content_id.clone());
                            log::info!(
                                "Summary generated for {}: [{}] {}",
                                content_id,
                                tags_str,
                                summary
                            );
                        }
                        return;
                    }
                    Err(e) => {
                        log::warn!("Gemini OAuth failed, falling back to API Key: {}", e);
                    }
                }
            }
        }

        // API key path — skip if no key configured (except for local/custom providers)
        let is_local_or_custom =
            provider_str == "custom" || provider_str == "ollama" || provider_str == "lmstudio";
        if api_key.is_empty() && !is_local_or_custom {
            log::warn!(
                "[SUMMARY] {} — no API key and not local provider (provider={})",
                content_id,
                provider_str
            );
            return;
        }
        let base_url = repo
            .get_setting("ai_custom_base_url")
            .ok()
            .flatten()
            .unwrap_or_default();

        log::info!(
            "[SUMMARY] {} — calling provider={} model={} base_url='{}' prompt_len={}",
            content_id,
            provider_str,
            model,
            base_url,
            prompt.len()
        );

        let provider = crate::ai::attention_analyzer::AnalysisProvider::from_str_with_base(
            &provider_str,
            &base_url,
        );
        match crate::ai::attention_analyzer::call_analysis_api(
            &provider, &api_key, &model, "", &prompt, 1024, true,
        )
        .await
        {
            Ok(raw) => {
                log::info!(
                    "[SUMMARY] {} — response received ({} chars): {}",
                    content_id,
                    raw.len(),
                    raw.chars().take(200).collect::<String>()
                );
                let (summary, tags, digest, category) = extract_summary_tags_digest(&raw);
                if !summary.is_empty() {
                    let tags_str = tags.join(",");
                    let _ = repo.update_summary_and_tags(
                        &content_id,
                        &summary,
                        &tags_str,
                        &digest,
                        &category,
                    );
                    let _ = app.emit("content-summary-ready", &content_id);
                    maybe_wiki_compile(db.clone(), content_id.clone());
                    log::info!(
                        "Summary generated for {}: [{}] {}",
                        content_id,
                        tags_str,
                        summary
                    );
                } else {
                    log::warn!(
                        "[SUMMARY] {} — empty summary extracted from raw response",
                        content_id
                    );
                }
            }
            Err(e) => {
                log::warn!("Summary generation failed for {}: {}", content_id, e);
            }
        }
    });
}

/// Extract summary, tags, digest, and category from AI response.
/// Expected format: {"tags":["标签1","标签2"],"summary":"一句话","digest":"段落总结","category":"类目"}
fn extract_summary_tags_digest(raw: &str) -> (String, Vec<String>, String, String) {
    let trimmed = raw.trim();
    // Strip markdown code block wrappers (```json ... ``` or ``` ... ```)
    let cleaned = if trimmed.starts_with("```") {
        let without_prefix = if let Some(rest) = trimmed.strip_prefix("```json") {
            rest
        } else {
            &trimmed[3..]
        };
        without_prefix
            .strip_suffix("```")
            .unwrap_or(without_prefix)
            .trim()
    } else {
        trimmed
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(cleaned) {
        let summary = v
            .get("summary")
            .and_then(|v| v.as_str())
            .or_else(|| v.get("text").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();

        let tags = v
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let digest = v
            .get("digest")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        // Category names stay short — anything longer is the AI rambling
        let category = v
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .chars()
            .take(24)
            .collect::<String>();

        if !summary.is_empty() {
            return (summary, tags, digest, category);
        }
    }
    // Not JSON — treat as plain text summary
    let stripped = trimmed
        .trim_matches('"')
        .trim_matches('「')
        .trim_matches('」');
    (
        stripped.trim().to_string(),
        vec![],
        String::new(),
        String::new(),
    )
}

/// Spawn an async task to clean URL article content via AI.
/// Only called for URL content AFTER the article body has been fetched.
/// Completely independent from the summary task.
pub fn spawn_clean_content_task(
    db: Arc<crate::storage::database::Database>,
    app: tauri::AppHandle,
    content_id: String,
    raw_text: String,
) {
    use tauri::Emitter;
    // Need substantial text to clean (bare URLs are too short)
    if raw_text.trim().len() < 200 {
        return;
    }

    // Check if feature is enabled
    let repo_check = crate::storage::repository::Repository::new(db.clone());
    let enabled = repo_check
        .get_setting("clean_content_enabled")
        .ok()
        .flatten()
        .unwrap_or_else(|| "true".to_string())
        == "true";
    if !enabled {
        return;
    }

    tauri::async_runtime::spawn(async move {
        let repo = crate::storage::repository::Repository::new(db.clone());

        let locale = crate::locale::resolve_locale(&db);

        let provider_str = repo
            .get_setting("ai_provider")
            .ok()
            .flatten()
            .unwrap_or_else(|| "anthropic".to_string());

        let provider_key = format!("ai_api_key_{}", provider_str);
        let api_key = repo
            .get_setting(&provider_key)
            .ok()
            .flatten()
            .or_else(|| repo.get_setting("ai_api_key").ok().flatten())
            .unwrap_or_default();

        let is_local_or_custom =
            provider_str == "custom" || provider_str == "ollama" || provider_str == "lmstudio";
        if api_key.is_empty() && !is_local_or_custom {
            // Try OAuth paths
            if provider_str == "openai" {
                if let Some(result) = crate::ai::attention_analyzer::try_codex_call(
                    db.clone(),
                    "You extract article body from noisy webpage text. Output clean Markdown only.",
                    &build_clean_prompt(&raw_text, &locale),
                    0.3,
                    false,
                )
                .await
                {
                    if let Ok(cleaned) = result {
                        save_clean_content(db.clone(), &repo, &app, &content_id, &cleaned);
                    }
                }
                return;
            }
            if provider_str == "google" {
                if let Some(result) = crate::ai::attention_analyzer::try_gemini_call(
                    db.clone(),
                    "You extract article body from noisy webpage text. Output clean Markdown only.",
                    &build_clean_prompt(&raw_text, &locale),
                    0.3,
                    false,
                )
                .await
                {
                    if let Ok(cleaned) = result {
                        save_clean_content(db.clone(), &repo, &app, &content_id, &cleaned);
                    }
                }
                return;
            }
            return;
        }

        let model = repo
            .get_setting("ai_model")
            .ok()
            .flatten()
            .unwrap_or_else(|| "claude-sonnet-4-6".to_string());
        let base_url = repo
            .get_setting("ai_custom_base_url")
            .ok()
            .flatten()
            .unwrap_or_default();

        let provider = crate::ai::attention_analyzer::AnalysisProvider::from_str_with_base(
            &provider_str,
            &base_url,
        );
        match crate::ai::attention_analyzer::call_analysis_api(
            &provider,
            &api_key,
            &model,
            "You extract article body from noisy webpage text. Output clean Markdown only.",
            &build_clean_prompt(&raw_text, &locale),
            4096,
            false,
        )
        .await
        {
            Ok(cleaned) => {
                save_clean_content(db.clone(), &repo, &app, &content_id, &cleaned);
            }
            Err(e) => {
                log::warn!("Clean content generation failed for {}: {}", content_id, e);
            }
        }
    });
}

fn build_clean_prompt(raw_text: &str, locale: &str) -> String {
    let content_for_ai: String = raw_text.chars().take(15000).collect();
    if crate::locale::is_english(locale) {
        format!(
            "The following is text scraped from a webpage, which contains navigation, menus, footers, and other irrelevant content.\n\
             Please extract the article body and output it as clean Markdown.\n\n\
             Requirements:\n\
             - Keep only the article body content (headings, paragraphs, lists, quotes, etc.)\n\
             - Remove navigation menus, headers, footers, cookie notices, ads, recommended links\n\
             - Preserve all languages in the content (don't translate)\n\
             - Format with Markdown: # headings, paragraph breaks, lists, > quotes\n\
             - Preserve the full article, don't abbreviate or summarize\n\
             - Output Markdown only, no explanations\n\n\
             Webpage text:\n{}",
            content_for_ai
        )
    } else {
        format!(
            "以下是从网页抓取的文本，包含导航栏、菜单、页脚等无关内容。\n\
             请提取文章正文，输出干净的 Markdown 格式。\n\n\
             要求：\n\
             - 只保留文章正文内容（标题、段落、列表、引用等）\n\
             - 删除导航菜单、页头页脚、Cookie提示、广告、推荐链接等\n\
             - 保留文章中所有语言（不要翻译，如果有中英双语就保留双语）\n\
             - 用 Markdown 格式组织：# 标题、段落分隔、列表、> 引用等\n\
             - 保留文章全文，不要缩写或总结\n\
             - 只输出 Markdown 正文，不要加任何解释\n\n\
             网页文本：\n{}",
            content_for_ai
        )
    }
}

fn save_clean_content(
    db: std::sync::Arc<crate::storage::database::Database>,
    repo: &crate::storage::repository::Repository,
    app: &tauri::AppHandle,
    content_id: &str,
    cleaned: &str,
) {
    use tauri::Emitter;
    // Strip markdown code block wrappers that AI sometimes adds
    let trimmed = cleaned.trim();
    let stripped = if trimmed.starts_with("```") {
        let without_prefix = if let Some(rest) = trimmed.strip_prefix("```markdown") {
            rest
        } else if let Some(rest) = trimmed.strip_prefix("```md") {
            rest
        } else {
            &trimmed[3..]
        };
        without_prefix
            .strip_suffix("```")
            .unwrap_or(without_prefix)
            .trim()
    } else {
        trimmed
    };
    if stripped.len() < 50 {
        log::warn!("Clean content too short for {}, skipping", content_id);
        return;
    }
    match repo.update_clean_content(content_id, stripped) {
        Ok(()) => {
            let _ = app.emit("content:clean-ready", content_id);
            log::info!(
                "Clean content saved for {} ({} chars)",
                content_id,
                stripped.len()
            );
            if !crate::features::KNOWLEDGE_AND_INSIGHTS {
                return;
            }
            // Trigger wiki recompile with the now-clean content
            let cid = content_id.to_string();
            let db_ref = db;
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if let Err(e) = crate::ai::wiki_engine::auto_compile(db_ref, &cid).await {
                    log::warn!("Wiki recompile after clean failed for {}: {}", cid, e);
                }
            });
        }
        Err(e) => {
            log::warn!("Failed to save clean content for {}: {}", content_id, e);
        }
    }
}

/// Close (destroy) the bubble window completely.
fn hide_bubble_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("bubble") {
        let _ = win.close();
        log::info!("Bubble window closed/destroyed");
    }
}

/// Debug logging command — writes to a local file so we can see what happens at runtime.
#[tauri::command]
pub fn debug_log(message: String) {
    let path = std::env::temp_dir().join("openwiki_debug.log");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let now = chrono::Local::now().format("%H:%M:%S%.3f");
        let _ = writeln!(f, "[{}] {}", now, message);
    }
    log::info!("[BUBBLE_DEBUG] {}", message);
}

/// Test AI API connection with the given provider, model, and key.
/// Returns Ok(model_response) on success, Err(error_message) on failure.
#[tauri::command]
pub async fn test_ai_connection(
    provider: String,
    model: String,
    api_key: String,
    base_url: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let base = base_url.unwrap_or_default();
    let p = crate::ai::attention_analyzer::AnalysisProvider::from_str_with_base(&provider, &base);
    let key = if crate::secure_store::is_secret_placeholder(&api_key) {
        let repo = crate::storage::repository::Repository::new(state.db.clone());
        repo.get_setting(&format!("ai_api_key_{}", provider))
            .map_err(|e| e.to_string())?
            .or_else(|| repo.get_setting("ai_api_key").ok().flatten())
            .unwrap_or_default()
    } else {
        api_key
    };

    crate::ai::attention_analyzer::call_analysis_api(
        &p,
        &key,
        &model,
        "",
        "Reply with this exact json object and nothing else: {\"status\":\"ok\"}",
        64,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_image_dirs(root: &Path) -> ImageStorageDirs {
        let captures = root.join("captures");
        let pending = captures.join(".pending");
        let thumbnails = root.join("thumbnails");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::create_dir_all(&thumbnails).unwrap();
        ImageStorageDirs {
            captures,
            pending,
            thumbnails,
        }
    }

    fn write_test_png(path: &Path, color: [u8; 4]) {
        let image = image::RgbaImage::from_pixel(4, 3, image::Rgba(color));
        image.save(path).unwrap();
    }

    fn image_event(path: &Path) -> CaptureEvent {
        CaptureEvent {
            content_type: "image".to_string(),
            preview: "test image".to_string(),
            source_app: "test".to_string(),
            raw_text: None,
            image_path: Some(path.to_string_lossy().to_string()),
        }
    }

    fn file_count(path: &Path) -> usize {
        std::fs::read_dir(path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_file())
            .count()
    }

    #[test]
    fn summary_char_count_uses_real_characters_not_bytes() {
        let short_chinese = "这次可以了。还有一个人提交了 PR，你看到没？";
        assert!(short_chinese.len() >= MIN_SUMMARY_CHARS);
        assert!(summary_char_count(short_chinese) < MIN_SUMMARY_CHARS);
    }

    #[test]
    fn retry_failure_only_replaces_missing_or_failed_url_text() {
        let url = "https://example.com/article";
        assert!(!has_successful_url_body(None, url));
        assert!(!has_successful_url_body(Some(url), url));
        assert!(!has_successful_url_body(
            Some("[读取失败] timeout\n\n原始链接: https://example.com/article"),
            url,
        ));
        assert!(has_successful_url_body(
            Some("Successfully fetched article body"),
            url,
        ));
    }

    #[test]
    fn summary_char_count_allows_substantive_chinese_text() {
        let text = "这是一段足够长的中文内容，用来描述一个完整观点：产品在处理短对话时不应该强行生成摘要，否则模型容易根据提示词里的示例乱补背景。";
        assert!(summary_char_count(text) >= MIN_SUMMARY_CHARS);
    }

    #[test]
    fn detects_cid_garbled_pdf_text() {
        let garbled = "# 标题\n\n(cid:499)(cid:732)(cid:499)(cid:732) —— (cid:440)(cid:133)(cid:1121)(cid:1328)(cid:704)(cid:150)(cid:192)\n\
            (cid:1409)(cid:846)(cid:1625)(cid:1644)(cid:131)(cid:693)(cid:693)(cid:303)(cid:512)";

        assert!(looks_like_cid_garbled_pdf_text(garbled));
    }

    #[test]
    fn does_not_flag_normal_text_with_one_literal_cid() {
        let normal = "# PDF Notes\n\nThis article mentions the literal token (cid:123) once, but the rest of the document is readable.";

        assert!(!looks_like_cid_garbled_pdf_text(normal));
    }

    #[test]
    fn normalizes_imported_urls_and_removes_fragments() {
        assert_eq!(
            normalize_imported_url("  (https://Example.com/docs?q=1#install).  "),
            Some("https://example.com/docs?q=1".to_string())
        );
        assert_eq!(
            normalize_imported_url("http://example.com"),
            Some("http://example.com/".to_string())
        );
    }

    #[test]
    fn rejects_invalid_or_unsupported_import_urls() {
        for value in [
            "",
            "example.com",
            "ftp://example.com/file",
            "javascript:alert(1)",
            "https://example.com/a path",
            "https://",
        ] {
            assert_eq!(normalize_imported_url(value), None, "accepted {value}");
        }
    }

    #[test]
    fn prepares_urls_with_job_wide_deduplication() {
        let entries = vec![
            UrlImportEntry {
                url: "https://example.com".to_string(),
            },
            UrlImportEntry {
                url: "https://example.com/#overview".to_string(),
            },
            UrlImportEntry {
                url: "(https://example.com).".to_string(),
            },
            UrlImportEntry {
                url: "ftp://example.com/file".to_string(),
            },
            UrlImportEntry {
                url: "https://example.org/article".to_string(),
            },
        ];

        assert_eq!(
            prepare_url_import(&entries),
            PreparedUrlImport {
                urls: vec![
                    "https://example.com/".to_string(),
                    "https://example.org/article".to_string(),
                ],
                skipped_duplicates: 2,
                skipped_invalid: 1,
            }
        );
    }

    #[test]
    fn bounds_url_import_job_and_url_sizes() {
        assert!(validate_url_import_count(MAX_URL_IMPORT_ENTRIES).is_ok());
        assert!(validate_url_import_count(MAX_URL_IMPORT_ENTRIES + 1).is_err());

        let oversized_url = format!(
            "https://example.com/{}",
            "a".repeat(MAX_IMPORTED_URL_LENGTH)
        );
        assert_eq!(normalize_imported_url(&oversized_url), None);
    }

    #[test]
    fn pending_image_save_moves_to_permanent_storage() {
        let root = tempfile::tempdir().unwrap();
        let dirs = test_image_dirs(root.path());
        let source = dirs.pending.join("pending.png");
        write_test_png(&source, [12, 34, 56, 255]);

        let prepared = prepare_image_for_save_in(source.to_str().unwrap(), "saved", &dirs).unwrap();
        assert!(!source.exists());
        assert!(prepared.final_path.is_file());
        assert!(prepared.thumbnail_path.as_ref().unwrap().is_file());

        prepared.finish();
        assert!(prepared.final_path.is_file());
        assert_eq!(file_count(&dirs.pending), 0);
    }

    #[test]
    fn external_image_import_copies_without_deleting_source() {
        let root = tempfile::tempdir().unwrap();
        let dirs = test_image_dirs(root.path());
        let source = root.path().join("external.png");
        write_test_png(&source, [90, 80, 70, 255]);

        let prepared =
            prepare_image_for_save_in(source.to_str().unwrap(), "imported", &dirs).unwrap();
        prepared.finish();

        assert!(source.is_file());
        assert!(prepared.final_path.is_file());
        assert!(prepared.thumbnail_path.as_ref().unwrap().is_file());
    }

    #[test]
    fn database_failure_restores_pending_image_and_removes_outputs() {
        let root = tempfile::tempdir().unwrap();
        let dirs = test_image_dirs(root.path());
        let source = dirs.pending.join("pending.png");
        write_test_png(&source, [1, 2, 3, 255]);
        let db = Arc::new(Database::new_in_memory().unwrap());
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE captured_content")
            .unwrap();

        assert!(save_content_auto_in(&db, image_event(&source), Some(&dirs)).is_err());
        assert!(source.is_file());
        assert_eq!(file_count(&dirs.captures), 0);
        assert_eq!(file_count(&dirs.thumbnails), 0);
    }

    #[test]
    fn thumbnail_failure_restores_pending_image_and_removes_final_copy() {
        let root = tempfile::tempdir().unwrap();
        let dirs = test_image_dirs(root.path());
        let source = dirs.pending.join("invalid.png");
        std::fs::write(&source, b"not a png").unwrap();

        assert!(prepare_image_for_save_in(source.to_str().unwrap(), "invalid", &dirs).is_err());
        assert!(source.is_file());
        assert_eq!(file_count(&dirs.captures), 0);
        assert_eq!(file_count(&dirs.thumbnails), 0);
    }

    #[test]
    fn duplicate_image_cleans_pending_without_creating_outputs() {
        let root = tempfile::tempdir().unwrap();
        let dirs = test_image_dirs(root.path());
        let first = dirs.pending.join("first.png");
        write_test_png(&first, [7, 8, 9, 255]);
        let db = Arc::new(Database::new_in_memory().unwrap());

        save_content_auto_in(&db, image_event(&first), Some(&dirs)).unwrap();
        let captures_before = file_count(&dirs.captures);
        let thumbnails_before = file_count(&dirs.thumbnails);
        let duplicate = dirs.pending.join("duplicate.png");
        write_test_png(&duplicate, [7, 8, 9, 255]);

        let error = save_content_auto_in(&db, image_event(&duplicate), Some(&dirs)).unwrap_err();
        assert_eq!(error, "Duplicate content");
        assert!(!duplicate.exists());
        assert_eq!(file_count(&dirs.captures), captures_before);
        assert_eq!(file_count(&dirs.thumbnails), thumbnails_before);
    }
}
