//! The last few copies, offered in the tray menu so that something copied without a bubble can
//! still be kept. They live in memory only and are gone when OpenWiki quits.

use super::content::detect_url;
use super::image_lifecycle::cleanup_pending_image;
use super::sensitive_filter::contains_sensitive_data;
use crate::storage::models::CaptureEvent;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const MAX_RECENT: usize = 8;
const LABEL_CHARS: usize = 26;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static RECENT: Mutex<VecDeque<RecentCopy>> = Mutex::new(VecDeque::new());

#[derive(Clone)]
pub struct RecentCopy {
    pub id: u64,
    pub event: CaptureEvent,
    /// Fingerprint shared with the saved item (see `commands::capture::event_hash`).
    pub hash: String,
    pub image_size: Option<(u64, u64)>,
    pub saved: bool,
}

/// Remembers a copy. Copying the same thing again moves it to the top. Text that looks like a
/// password or a key is never kept here, whatever the filter setting says.
pub fn remember(event: &CaptureEvent, hash: String, image_size: Option<(u64, u64)>, saved: bool) {
    if event.raw_text.as_deref().is_some_and(contains_sensitive_data) {
        return;
    }
    let mut event = event.clone();
    if let Some(path) = event.image_path.take() {
        // The bubble deletes or moves its own picture, so this list needs one that belongs to it.
        match duplicate_image(&path) {
            Some(copy) => event.image_path = Some(copy),
            None => return,
        }
    }
    let Ok(mut recent) = RECENT.lock() else { return };
    let already_saved = match recent.iter().position(|item| item.hash == hash) {
        Some(at) => recent.remove(at).is_some_and(|old| {
            drop_image(&old);
            old.saved
        }),
        None => false,
    };
    recent.push_front(RecentCopy {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        event,
        hash,
        image_size,
        saved: saved || already_saved,
    });
    while recent.len() > MAX_RECENT {
        if let Some(old) = recent.pop_back() {
            drop_image(&old);
        }
    }
}

pub fn list() -> Vec<RecentCopy> {
    RECENT.lock().map(|recent| recent.iter().cloned().collect()).unwrap_or_default()
}

pub fn get(id: u64) -> Option<RecentCopy> {
    RECENT.lock().ok()?.iter().find(|item| item.id == id).cloned()
}

/// Ticks or unticks the copy with this fingerprint. Returns whether anything changed.
pub fn set_saved(hash: &str, saved: bool) -> bool {
    let Ok(mut recent) = RECENT.lock() else { return false };
    match recent.iter_mut().find(|item| item.hash == hash && item.saved != saved) {
        Some(item) => {
            item.saved = saved;
            true
        }
        None => false,
    }
}

pub fn clear() {
    if let Ok(mut recent) = RECENT.lock() {
        recent.drain(..).for_each(|old| drop_image(&old));
    }
}

fn drop_image(item: &RecentCopy) {
    if let Some(path) = item.event.image_path.as_deref() {
        let _ = cleanup_pending_image(path);
    }
}

/// A second pending picture with the same content. Leftovers are swept at the next start.
pub fn duplicate_image(path: &str) -> Option<String> {
    let source = Path::new(path);
    let copy = source.with_file_name(format!("{}.png", uuid::Uuid::new_v4()));
    if std::fs::hard_link(source, &copy).is_err() {
        if let Err(error) = std::fs::copy(source, &copy) {
            log::warn!("Could not keep a copied image for the recent list: {}", error);
            return None;
        }
    }
    Some(copy.to_string_lossy().to_string())
}

/// One line for the tray menu.
pub fn menu_label(item: &RecentCopy, zh: bool) -> String {
    let what = match item.event.raw_text.as_deref() {
        None => {
            let name = if zh { "图片" } else { "Image" };
            match item.image_size {
                Some((w, h)) => format!("{} {}×{}", name, w, h),
                None => name.to_string(),
            }
        }
        Some(text) => {
            let text = match detect_url(text) {
                Some(url) => url
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .trim_start_matches("www.")
                    .to_string(),
                None => text.split_whitespace().collect::<Vec<_>>().join(" "),
            };
            if text.chars().count() > LABEL_CHARS {
                format!("{}…", text.chars().take(LABEL_CHARS).collect::<String>())
            } else {
                text
            }
        }
    };
    let mark = if item.saved { "✓ " } else { "" };
    // A single "&" would be read as a keyboard mnemonic and disappear.
    format!("{}{}", mark, what).replace('&', "&&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(raw: &str) -> CaptureEvent {
        CaptureEvent {
            content_type: "text".into(),
            preview: String::new(),
            source_app: "Test".into(),
            raw_text: Some(raw.into()),
            image_path: None,
        }
    }

    // The list is shared, so everything about it is checked in one test.
    #[test]
    fn keeps_the_latest_copies_without_repeats_or_secrets() {
        clear();
        for i in 0..MAX_RECENT + 2 {
            remember(&text(&format!("copy {i}")), format!("h{i}"), None, false);
        }
        assert_eq!(list().len(), MAX_RECENT);
        assert_eq!(list()[0].hash, "h9");

        assert!(set_saved("h5", true));
        remember(&text("copy 5"), "h5".into(), None, false);
        assert_eq!(list().len(), MAX_RECENT);
        assert_eq!(list()[0].hash, "h5");
        assert!(list()[0].saved, "copying it again must not forget that it was kept");

        remember(&text("password=mysecretpass"), "secret".into(), None, false);
        assert!(list().iter().all(|item| item.hash != "secret"));
        clear();
        assert!(list().is_empty());
    }

    #[test]
    fn labels_are_short_single_lines() {
        let mut item = RecentCopy {
            id: 1,
            event: text("第一行\n  第二行 A&B"),
            hash: String::new(),
            image_size: None,
            saved: true,
        };
        assert_eq!(menu_label(&item, true), "✓ 第一行 第二行 A&&B");
        item.saved = false;
        item.event = text("https://www.example.com/a/very/long/path/that/keeps/going");
        assert_eq!(menu_label(&item, true), "example.com/a/very/long/pa…");
        item.event.raw_text = None;
        item.image_size = Some((1200, 800));
        assert_eq!(menu_label(&item, true), "图片 1200×800");
    }
}
