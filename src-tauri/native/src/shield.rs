//! `privacy.hideFromCapture`: keeping Rebuffer's windows out of screenshots
//! and screen recordings.
//!
//! Windows gives the screen and every capture the same frame, so an app
//! cannot look one way to the user and another way to a recording. What it
//! can do is ask to be left out of captures altogether: with
//! `WDA_EXCLUDEFROMCAPTURE` the window is drawn on screen as usual and is
//! missing from PrintScreen, the Snipping Tool, OBS, Game Bar and screen
//! sharing. It needs Windows 10 2004; older systems refuse the value, which is
//! logged and otherwise ignored.
//!
//! The flag belongs to the window handle and outlives hide and show, but a
//! window has no handle until winit creates it: callers apply it again once a
//! window is shown.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

/// Includes `window` in captures or leaves it out. A window not created yet
/// is skipped.
pub fn apply(window: &slint::Window, hide: bool) {
    let Some(hwnd) = crate::reveal::hwnd(window) else {
        return;
    };
    let affinity = if hide {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    // FFI: our own live top-level window.
    if let Err(e) = unsafe { SetWindowDisplayAffinity(HWND(hwnd as *mut _), affinity) } {
        tracing::warn!("display affinity (hide from capture: {hide}) not set: {e}");
    }
}
