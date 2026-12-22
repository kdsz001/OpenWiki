//! Remembers which app the user was in, so OpenWiki can hand the keyboard back to it.

/// The app that had the keyboard: a process id on macOS, a window handle on Windows.
#[derive(Clone, Copy)]
pub struct PreviousApp(isize);

#[cfg(target_os = "macos")]
pub fn front_pid() -> Option<i32> {
    use objc2::runtime::{AnyClass, AnyObject};
    unsafe {
        let workspace: *const AnyObject =
            objc2::msg_send![AnyClass::get("NSWorkspace")?, sharedWorkspace];
        let front: *const AnyObject = objc2::msg_send![workspace, frontmostApplication];
        if front.is_null() {
            return None;
        }
        let pid: i32 = objc2::msg_send![front, processIdentifier];
        (pid > 0).then_some(pid)
    }
}

/// The app in front right now, unless that is OpenWiki itself.
pub fn current() -> Option<PreviousApp> {
    #[cfg(target_os = "macos")]
    {
        front_pid()
            .filter(|pid| *pid as u32 != std::process::id())
            .map(|pid| PreviousApp(pid as isize))
    }
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let window = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(window, &mut pid);
        (!window.is_null() && pid != std::process::id()).then_some(PreviousApp(window as isize))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    None
}

impl PreviousApp {
    /// Brings that app back to the front. On macOS this must run on the main thread.
    pub fn activate(self) {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2::runtime::{AnyClass, AnyObject};
            const IGNORING_OTHER_APPS: usize = 1 << 1;
            let Some(running) = AnyClass::get("NSRunningApplication") else { return };
            let app: *const AnyObject =
                objc2::msg_send![running, runningApplicationWithProcessIdentifier: self.0 as i32];
            if !app.is_null() {
                let _: bool = objc2::msg_send![app, activateWithOptions: IGNORING_OTHER_APPS];
            }
        }
        #[cfg(target_os = "windows")]
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(self.0 as _);
        }
    }
}
