//! The round bubble: a small glass circle near a corner of the screen that opens into a capsule
//! under the mouse.
//!
//! The window is as wide as the widest capsule from the start and only the glass inside it changes
//! size, so nothing jumps when it opens. Clicks beside the glass go through to whatever is behind.

use super::detector::monitor_at_cursor;
#[cfg(target_os = "macos")]
use super::detector::{make_window_transparent, show_bubble_without_focus};
use crate::commands::capture::AppState;
use crate::storage::repository::Repository;
use crate::window_focus::{self, PreviousApp};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

const WINDOW_W: f64 = 336.0;
const WINDOW_H: f64 = 64.0;
/// Room around the glass for its own edge and shadow.
const INSET: f64 = 8.0;
const CIRCLE: f64 = 48.0;
/// Distance between the circle and the edges of the usable screen.
const MARGIN: f64 = 20.0;
const FADE: Duration = Duration::from_millis(180);
/// Destroying a webview that is still drawing can crash WebKit, so it stays hidden for a while
/// first (same reason as the football field in `detector`).
const DESTROY_DELAY: Duration = Duration::from_millis(600);
/// A page that never reports ready must not block every later bubble.
const READY_TIMEOUT: Duration = Duration::from_secs(8);
/// Where the user dragged the circle to. Cleared when a preset position is picked in Settings.
const SPOT_KEY: &str = "bubble_custom_position";

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Side {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy)]
struct Session {
    id: u64,
    /// The side the circle sits on; the capsule opens away from it.
    side: Side,
    glass_w: f64,
    started: Instant,
    shown: bool,
    closing: bool,
    dragging: bool,
    mouse_over: bool,
    /// The native view behind the page (macOS), or 0 when the page draws its own background.
    backing: usize,
    /// Who had the keyboard before the note field took it.
    typing_over: Option<PreviousApp>,
}

/// A rectangle in logical screen points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

/// The dragged-to place, as distances to the nearest edges so that it fits any screen.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Spot {
    from_right: bool,
    x: f64,
    from_bottom: bool,
    y: f64,
}

impl Spot {
    fn of(center: (f64, f64), area: Area) -> Self {
        let from_right = center.0 > (area.left + area.right) / 2.0;
        let from_bottom = center.1 > (area.top + area.bottom) / 2.0;
        Spot {
            from_right,
            x: if from_right { area.right - center.0 } else { center.0 - area.left },
            from_bottom,
            y: if from_bottom { area.bottom - center.1 } else { center.1 - area.top },
        }
    }

    fn center_in(self, area: Area) -> (f64, f64) {
        let x = if self.from_right { area.right - self.x } else { area.left + self.x };
        let y = if self.from_bottom { area.bottom - self.y } else { area.top + self.y };
        keep_inside((x, y), area)
    }
}

fn keep_inside(center: (f64, f64), area: Area) -> (f64, f64) {
    let r = CIRCLE / 2.0 + 4.0;
    (
        center.0.min(area.right - r).max(area.left + r),
        center.1.min(area.bottom - r).max(area.top + r),
    )
}

fn preset_center(preset: &str, area: Area) -> (Side, (f64, f64)) {
    let edge = MARGIN + CIRCLE / 2.0;
    let (side, x) = if preset.ends_with("left") {
        (Side::Left, area.left + edge)
    } else if preset.ends_with("center") {
        (Side::Center, (area.left + area.right) / 2.0)
    } else {
        (Side::Right, area.right - edge)
    };
    let y = if preset.starts_with("top") { area.top + edge } else { area.bottom - edge };
    (side, (x, y))
}

/// Left edge of the glass inside the window.
fn glass_x(side: Side, width: f64) -> f64 {
    match side {
        Side::Left => INSET,
        Side::Center => (WINDOW_W - width) / 2.0,
        Side::Right => WINDOW_W - INSET - width,
    }
}

/// Top-left corner of the window that puts the circle's center at `center`.
fn window_origin(side: Side, center: (f64, f64)) -> (f64, f64) {
    (center.0 - glass_x(side, CIRCLE) - CIRCLE / 2.0, center.1 - WINDOW_H / 2.0)
}

fn over_glass(side: Side, width: f64, (x, y): (f64, f64)) -> bool {
    let left = glass_x(side, width);
    (left..=left + width).contains(&x) && (INSET..=INSET + CIRCLE).contains(&y)
}

/// The part of the monitor that the menu bar, the Dock and the taskbar leave free.
fn usable_area(monitor: &tauri::Monitor) -> Area {
    let scale = monitor.scale_factor();
    let origin = monitor.position().to_logical::<f64>(scale);
    let work = monitor.work_area();
    let pos = work.position.to_logical::<f64>(scale);
    let size = work.size.to_logical::<f64>(scale);
    // Tauri reports the macOS work area with the monitor's top edge, so split the missing height
    // ourselves: menu bar on top (at most ~38pt), Dock below.
    #[cfg(target_os = "macos")]
    let top = {
        let full = monitor.size().to_logical::<f64>(scale);
        origin.y + (full.height - size.height).clamp(0.0, 38.0)
    };
    #[cfg(not(target_os = "macos"))]
    let top = {
        let _ = origin;
        pos.y
    };
    Area { left: pos.x, top, right: pos.x + size.width, bottom: top + size.height }
}

/// Cursor position on the whole desktop: logical points on macOS, physical pixels elsewhere
/// (same coordinate quirks as `monitor_at_cursor`).
fn cursor_on_desktop(app: &AppHandle) -> Option<(f64, f64)> {
    let cursor = app.cursor_position().ok()?;
    #[cfg(target_os = "macos")]
    let unit = app.primary_monitor().ok().flatten().map_or(1.0, |m| m.scale_factor());
    #[cfg(not(target_os = "macos"))]
    let unit = 1.0;
    Some((cursor.x / unit, cursor.y / unit))
}

/// Cursor position inside the window, in logical points.
fn cursor_in_window(app: &AppHandle, win: &WebviewWindow) -> Option<(f64, f64)> {
    let cursor = cursor_on_desktop(app)?;
    let scale = win.scale_factor().ok()?;
    let origin = win.outer_position().ok()?;
    #[cfg(target_os = "macos")]
    {
        let origin = origin.to_logical::<f64>(scale);
        Some((cursor.0 - origin.x, cursor.1 - origin.y))
    }
    #[cfg(not(target_os = "macos"))]
    Some(((cursor.0 - origin.x as f64) / scale, (cursor.1 - origin.y as f64) / scale))
}

fn with_session<T>(f: impl FnOnce(&mut Session) -> T) -> Option<T> {
    SESSION.lock().ok()?.as_mut().map(f)
}

/// Creates the bubble, hidden until its page reports ready. Runs on the main thread.
pub fn show(app: &AppHandle, preset: &str) -> bool {
    let Some(monitor) = monitor_at_cursor(app) else { return false };
    let area = usable_area(&monitor);
    let spot = Repository::new(app.state::<AppState>().db.clone())
        .get_setting(SPOT_KEY)
        .ok()
        .flatten()
        .and_then(|saved| serde_json::from_str::<Spot>(&saved).ok());
    let (side, center) = match spot {
        Some(spot) => {
            (if spot.from_right { Side::Right } else { Side::Left }, spot.center_in(area))
        }
        None => preset_center(preset, area),
    };
    let (x, y) = window_origin(side, center);

    let win = match WebviewWindowBuilder::new(app, "bubble", WebviewUrl::App("/bubble".into()))
        .title("")
        .inner_size(WINDOW_W, WINDOW_H)
        .position(x, y)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .accept_first_mouse(true)
        .build()
    {
        Ok(win) => win,
        Err(error) => {
            log::error!("Failed to create the round bubble: {}", error);
            return false;
        }
    };

    #[cfg(target_os = "macos")]
    let backing = {
        make_window_transparent(&win);
        native::add_backing(&win, glass_x(side, CIRCLE), CIRCLE)
    };
    #[cfg(not(target_os = "macos"))]
    let backing = 0;

    let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut session) = SESSION.lock() {
        *session = Some(Session {
            id,
            side,
            glass_w: CIRCLE,
            started: Instant::now(),
            shown: false,
            closing: false,
            dragging: false,
            mouse_over: false,
            backing,
            typing_over: None,
        });
    }
    let _ = win.set_ignore_cursor_events(true);
    watch_mouse(app.clone(), id);
    log::info!("Round bubble created at ({:.0}, {:.0}), side={:?}", center.0, center.1, side);
    true
}

/// Follows the mouse while the bubble is up. A page in a window without focus gets no hover
/// events, and clicks beside the glass have to reach whatever is behind it.
fn watch_mouse(app: AppHandle, id: u64) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(40));
        let (done, wait) = std::sync::mpsc::channel();
        let handle = app.clone();
        let queued = app.run_on_main_thread(move || {
            let _ = done.send(track_mouse(&handle, id));
        });
        if queued.is_err() || wait.recv() != Ok(true) {
            break;
        }
    });
}

/// One look at the mouse. Returns false once this bubble is gone.
fn track_mouse(app: &AppHandle, id: u64) -> bool {
    let Some(session) = with_session(|s| *s).filter(|s| s.id == id && !s.closing) else {
        return false;
    };
    let Some(win) = app.get_webview_window("bubble") else { return false };
    if !session.shown {
        if session.started.elapsed() > READY_TIMEOUT {
            log::warn!("The bubble page never became ready, closing it");
            retire(app);
            return false;
        }
        return true;
    }
    if session.dragging {
        return true;
    }
    let mouse_over = cursor_in_window(app, &win)
        .is_some_and(|at| over_glass(session.side, session.glass_w, at));
    if mouse_over != session.mouse_over {
        with_session(|s| s.mouse_over = mouse_over);
        let _ = win.set_ignore_cursor_events(!mouse_over);
        let _ = app.emit("bubble:hover", mouse_over);
    }
    true
}

#[derive(Serialize)]
pub struct RoundBubble {
    side: Side,
    /// The system draws the glass; otherwise the page has to draw a background.
    native: bool,
}

/// What the page needs to know, or `None` while another bubble style is in use.
#[tauri::command]
pub fn get_round_bubble() -> Option<RoundBubble> {
    with_session(|s| (!s.closing).then_some(RoundBubble { side: s.side, native: s.backing != 0 }))
        .flatten()
}

/// The page has drawn the circle: fade it in without taking the keyboard.
#[tauri::command]
pub fn round_bubble_ready(app: AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(win) = handle.get_webview_window("bubble") else { return };
        if with_session(|s| std::mem::replace(&mut s.shown, true)) != Some(false) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            native::set_alpha(&win, 0.0, None);
            show_bubble_without_focus(&win);
            native::set_alpha(&win, 1.0, Some(FADE));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = win.show();
    });
}

/// Opens or closes the capsule to the width the page needs.
#[tauri::command]
pub fn set_round_bubble_width(app: AppHandle, width: f64) {
    let width = width.clamp(CIRCLE, WINDOW_W - 2.0 * INSET);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(session) = with_session(|s| {
            s.glass_w = width;
            *s
        }) else {
            return;
        };
        if session.closing || handle.get_webview_window("bubble").is_none() {
            return;
        }
        #[cfg(target_os = "macos")]
        native::set_backing(session.backing, glass_x(session.side, width), width, Some(FADE));
    });
}

/// Gives the bubble the keyboard for the note field, remembering who had it.
#[tauri::command]
pub fn focus_round_bubble(app: AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let previous = window_focus::current();
        with_session(|s| s.typing_over = previous.or(s.typing_over));
        if let Some(win) = handle.get_webview_window("bubble") {
            let _ = win.set_focus();
        }
    });
}

/// Moves the bubble along with the mouse until the button is let go, then remembers the place.
#[tauri::command]
pub fn drag_round_bubble(app: AppHandle) {
    std::thread::spawn(move || {
        let mut grab: Option<(f64, f64)> = None;
        loop {
            let (done, wait) = std::sync::mpsc::channel();
            let handle = app.clone();
            let queued = app.run_on_main_thread(move || {
                let _ = done.send(drag_step(&handle, grab));
            });
            match wait.recv() {
                Ok(Some(held)) if queued.is_ok() => grab = Some(held),
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    });
}

/// One step of a drag. Returns where the window is held, or `None` when the drag is over.
fn drag_step(app: &AppHandle, grab: Option<(f64, f64)>) -> Option<(f64, f64)> {
    let win = app.get_webview_window("bubble")?;
    if with_session(|s| s.closing)? {
        return None;
    }
    if !left_button_down() {
        if grab.is_some() {
            settle(app, &win);
        }
        with_session(|s| s.dragging = false);
        return None;
    }
    let Some(grab) = grab else {
        with_session(|s| s.dragging = true);
        return cursor_in_window(app, &win);
    };
    let cursor = cursor_on_desktop(app)?;
    #[cfg(target_os = "macos")]
    let _ = win.set_position(tauri::LogicalPosition::new(cursor.0 - grab.0, cursor.1 - grab.1));
    #[cfg(not(target_os = "macos"))]
    {
        let scale = win.scale_factor().unwrap_or(1.0);
        let _ = win.set_position(tauri::PhysicalPosition::new(
            (cursor.0 - grab.0 * scale) as i32,
            (cursor.1 - grab.1 * scale) as i32,
        ));
    }
    Some(grab)
}

/// The drag ended: the circle belongs to the nearer side of this screen from now on.
fn settle(app: &AppHandle, win: &WebviewWindow) {
    let (Some(monitor), Some(session)) = (monitor_at_cursor(app), with_session(|s| *s)) else {
        return;
    };
    let (Ok(origin), Ok(scale)) = (win.outer_position(), win.scale_factor()) else { return };
    let origin = origin.to_logical::<f64>(scale);
    let area = usable_area(&monitor);
    let left = origin.x + glass_x(session.side, session.glass_w);
    let right = left + session.glass_w;
    let on_right = (left + right) / 2.0 > (area.left + area.right) / 2.0;
    let side = if on_right { Side::Right } else { Side::Left };
    let x = if on_right { right - CIRCLE / 2.0 } else { left + CIRCLE / 2.0 };
    let center = keep_inside((x, origin.y + WINDOW_H / 2.0), area);

    with_session(|s| s.side = side);
    let (x, y) = window_origin(side, center);
    let _ = win.set_position(tauri::LogicalPosition::new(x, y));
    #[cfg(target_os = "macos")]
    native::set_backing(session.backing, glass_x(side, session.glass_w), session.glass_w, None);
    let _ = app.emit("bubble:side", side);

    let repo = Repository::new(app.state::<AppState>().db.clone());
    let spot = serde_json::to_string(&Spot::of(center, area)).unwrap_or_default();
    if let Err(error) = repo.update_setting(SPOT_KEY, &spot) {
        log::warn!("Failed to remember where the bubble was dragged to: {}", error);
    }
}

/// Fades the round bubble out and destroys it. Returns false if there is none. A copy made in the
/// meantime then gets a bubble of its own.
pub fn retire(app: &AppHandle) -> bool {
    let Some(first) = with_session(|s| !std::mem::replace(&mut s.closing, true)) else {
        return false;
    };
    if !first {
        return true;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let on_main = |step: fn(&AppHandle)| {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || step(&handle));
        };
        on_main(|app| {
            if let Some(win) = app.get_webview_window("bubble") {
                let _ = win.set_ignore_cursor_events(true);
                #[cfg(target_os = "macos")]
                native::set_alpha(&win, 0.0, Some(FADE));
            }
        });
        std::thread::sleep(FADE);
        on_main(|app| {
            if let Some(win) = app.get_webview_window("bubble") {
                let _ = win.hide();
            }
            if let Some(previous) = with_session(|s| s.typing_over.take()).flatten() {
                previous.activate();
            }
        });
        std::thread::sleep(DESTROY_DELAY);
        on_main(|app| {
            if let Ok(mut session) = SESSION.lock() {
                *session = None;
            }
            if let Some(win) = app.get_webview_window("bubble") {
                let _ = win.destroy();
            }
            let pending = app.state::<AppState>().pending_capture.clone();
            let waiting = pending.lock().map(|p| p.is_some()).unwrap_or(false);
            if waiting {
                super::detector::schedule_bubble_window(app);
            }
        });
    });
    true
}

fn left_button_down() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        let Some(event) = objc2::runtime::AnyClass::get("NSEvent") else { return false };
        let buttons: usize = objc2::msg_send![event, pressedMouseButtons];
        buttons & 1 != 0
    }
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        GetAsyncKeyState(VK_LBUTTON as i32) < 0
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    false
}

/// The native glass behind the page. Everything here runs on the main thread.
#[cfg(target_os = "macos")]
mod native {
    use super::{CIRCLE, INSET};
    use objc2::encode::{Encode, Encoding};
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::time::Duration;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        origin: Point,
        size: Size,
    }
    unsafe impl Encode for Point {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for Size {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for Rect {
        const ENCODING: Encoding = Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
    }

    fn frame(x: f64, width: f64) -> Rect {
        Rect { origin: Point { x, y: INSET }, size: Size { width, height: CIRCLE } }
    }

    fn content_view(win: &tauri::WebviewWindow) -> Option<*const AnyObject> {
        match win.window_handle().ok()?.as_raw() {
            RawWindowHandle::AppKit(handle) => Some(handle.ns_view.as_ptr() as *const AnyObject),
            _ => None,
        }
    }

    /// Puts Liquid Glass (macOS 26 and later) or the older frosted material behind the page.
    /// Returns the view's address, valid for as long as the window exists.
    pub fn add_backing(win: &tauri::WebviewWindow, x: f64, width: f64) -> usize {
        const BELOW: isize = -1; // NSWindowBelow
        let Some(parent) = content_view(win) else { return 0 };
        let radius = CIRCLE / 2.0;
        unsafe {
            let view: *mut AnyObject = if let Some(glass) = AnyClass::get("NSGlassEffectView") {
                let view: *mut AnyObject = msg_send![glass, alloc];
                let view: *mut AnyObject = msg_send![view, initWithFrame: frame(x, width)];
                if view.is_null() {
                    return 0;
                }
                let _: () = msg_send![view, setCornerRadius: radius];
                view
            } else if let Some(frosted) = AnyClass::get("NSVisualEffectView") {
                const POPOVER: isize = 6; // NSVisualEffectMaterialPopover
                const ACTIVE: isize = 1; // NSVisualEffectStateActive
                let view: *mut AnyObject = msg_send![frosted, alloc];
                let view: *mut AnyObject = msg_send![view, initWithFrame: frame(x, width)];
                if view.is_null() {
                    return 0;
                }
                let _: () = msg_send![view, setMaterial: POPOVER];
                let _: () = msg_send![view, setState: ACTIVE];
                let _: () = msg_send![view, setWantsLayer: true];
                let layer: *mut AnyObject = msg_send![view, layer];
                let _: () = msg_send![layer, setCornerRadius: radius];
                let _: () = msg_send![layer, setMasksToBounds: true];
                view
            } else {
                return 0;
            };
            let nothing: *const AnyObject = std::ptr::null();
            let _: () = msg_send![parent, addSubview: &*view, positioned: BELOW, relativeTo: nothing];
            let _: () = msg_send![view, release]; // the window keeps it from here on
            view as usize
        }
    }

    /// Runs `change` inside one animation, or at once without a duration or with Reduce Motion on.
    unsafe fn animate(target: *const AnyObject, over: Option<Duration>, change: impl Fn(*const AnyObject)) {
        let calm: bool = AnyClass::get("NSWorkspace").is_some_and(|cls| {
            let workspace: *const AnyObject = msg_send![cls, sharedWorkspace];
            let reduce: bool = msg_send![workspace, accessibilityDisplayShouldReduceMotion];
            reduce
        });
        match (over.filter(|_| !calm), AnyClass::get("NSAnimationContext")) {
            (Some(over), Some(context)) => {
                let _: () = msg_send![context, beginGrouping];
                let current: *const AnyObject = msg_send![context, currentContext];
                let _: () = msg_send![current, setDuration: over.as_secs_f64()];
                let animated: *const AnyObject = msg_send![target, animator];
                change(animated);
                let _: () = msg_send![context, endGrouping];
            }
            _ => change(target),
        }
    }

    pub fn set_backing(view: usize, x: f64, width: f64, over: Option<Duration>) {
        if view == 0 {
            return;
        }
        unsafe {
            animate(view as *const AnyObject, over, |view| {
                let _: () = msg_send![view, setFrame: frame(x, width)];
            });
        }
    }

    pub fn set_alpha(win: &tauri::WebviewWindow, alpha: f64, over: Option<Duration>) {
        let Some(view) = content_view(win) else { return };
        unsafe {
            let window: *const AnyObject = msg_send![view, window];
            if window.is_null() {
                return;
            }
            animate(window, over, |window| {
                let _: () = msg_send![window, setAlphaValue: alpha];
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = Area { left: -1920.0, top: 25.0, right: 0.0, bottom: 1000.0 };

    #[test]
    fn presets_put_the_circle_near_its_corner() {
        assert_eq!(preset_center("bottom-right", SCREEN), (Side::Right, (-44.0, 956.0)));
        assert_eq!(preset_center("top-left", SCREEN), (Side::Left, (-1876.0, 69.0)));
        assert_eq!(preset_center("bottom-center", SCREEN), (Side::Center, (-960.0, 956.0)));
    }

    #[test]
    fn the_circle_stays_put_while_the_capsule_opens() {
        for side in [Side::Left, Side::Center, Side::Right] {
            let (x, y) = window_origin(side, (500.0, 500.0));
            assert_eq!(x + glass_x(side, CIRCLE) + CIRCLE / 2.0, 500.0);
            assert_eq!(y + INSET + CIRCLE / 2.0, 500.0);
        }
        assert_eq!(glass_x(Side::Right, 200.0) + 200.0, glass_x(Side::Right, CIRCLE) + CIRCLE);
        assert_eq!(glass_x(Side::Left, 200.0), glass_x(Side::Left, CIRCLE));
    }

    #[test]
    fn only_the_glass_takes_the_mouse() {
        let circle = |x| over_glass(Side::Right, CIRCLE, (x, 32.0));
        assert!(circle(WINDOW_W - 32.0));
        assert!(!circle(100.0));
        assert!(over_glass(Side::Right, 300.0, (100.0, 32.0)));
        assert!(!over_glass(Side::Right, 300.0, (100.0, 2.0)));
    }

    #[test]
    fn a_dragged_spot_carries_over_to_another_screen() {
        let spot = Spot::of((-100.0, 900.0), SCREEN);
        assert_eq!(spot, Spot { from_right: true, x: 100.0, from_bottom: true, y: 100.0 });
        let laptop = Area { left: 0.0, top: 38.0, right: 1440.0, bottom: 860.0 };
        assert_eq!(spot.center_in(laptop), (1340.0, 760.0));

        let far = Spot { from_right: false, x: 9000.0, from_bottom: true, y: 0.0 };
        assert_eq!(far.center_in(laptop), (1412.0, 832.0));
    }
}
