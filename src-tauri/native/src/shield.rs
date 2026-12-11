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
//!
//! Changing it is not free. 1.3.7 set it on every settings refresh, and the
//! settings window (glass: OpenGL, translucent) turned into a white rectangle
//! that ignored clicks after a theme change or a toggle; nothing else in that
//! release ran on those clicks. So it is changed only when it differs from
//! what the window has, and only on a window that is not on screen: the popup
//! while hidden or before its first frame, the settings window when it opens.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

/// Includes `window` in captures or leaves it out. A window not created yet
/// is skipped.
pub fn apply(window: &slint::Window, hide: bool) {
    let Some(hwnd) = crate::reveal::hwnd(window) else {
        return;
    };
    let hwnd = HWND(hwnd as *mut _);
    let affinity = if hide {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    let mut current = 0u32;
    // FFI: our own live top-level window and a valid out-parameter.
    if unsafe { GetWindowDisplayAffinity(hwnd, &mut current) }.is_ok() && current == affinity.0 {
        return;
    }
    // FFI: our own live top-level window.
    match unsafe { SetWindowDisplayAffinity(hwnd, affinity) } {
        Ok(()) => tracing::info!("hide from capture: {hide}"),
        Err(e) => tracing::warn!("display affinity (hide from capture: {hide}) not set: {e}"),
    }
}
