//! Updates: when to look for one, the window that offers it, and running the
//! installer. Reading GitHub and checking the download is
//! `rebuffer_core::update`.
//!
//! An installed copy looks 20 seconds after it starts and every six hours
//! after that, while `behavior.checkUpdates` is on; the About page can look at
//! any time. A newer release opens the update window. Nothing is downloaded or
//! installed until the user presses Update: the download is checked against
//! the size and SHA-256 GitHub reports, then the installer runs silently with
//! `/S /UPDATE /R`. It installs per machine, so Windows asks for elevation;
//! once it has started, Rebuffer quits and the installer starts the new one.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use rebuffer_core::api::Core;
use rebuffer_core::update::{self, Release};
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, SharedString};

use crate::i18n::{tr, tr_with};
use crate::ui::UpdateWindow;

const FIRST_CHECK: Duration = Duration::from_secs(20);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

struct Window {
    ui: UpdateWindow,
    release: Release,
    reveal: crate::reveal::Reveal,
    /// Bumped by Later: a download still running for an older offer is
    /// dropped when it ends.
    attempt: Cell<u32>,
}

thread_local! {
    static WINDOW: RefCell<Option<Rc<Window>>> = const { RefCell::new(None) };
    static CORE: RefCell<Option<Rc<Core>>> = const { RefCell::new(None) };
    static TIMER: slint::Timer = slint::Timer::default();
    /// The version the user put off with Later: the periodic check does not
    /// raise the window for it again in this session.
    static DECLINED: RefCell<Option<String>> = const { RefCell::new(None) };
    static CHECKING: Cell<bool> = const { Cell::new(false) };
}

fn with<R>(f: impl FnOnce(&Rc<Window>) -> R) -> Option<R> {
    let w = WINDOW.with(|w| w.borrow().clone());
    w.as_ref().map(f)
}

/// Where installers are downloaded to: `%LOCALAPPDATA%\Rebuffer\updates`.
fn download_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Rebuffer")
        .join("updates")
}

/// Starts the periodic check. Only for an installed copy: a development
/// build is updated by building it.
pub fn start(core: Rc<Core>, installed: bool) {
    CORE.with(|c| *c.borrow_mut() = Some(core));
    // Whatever an earlier update downloaded has been installed by now, or
    // was abandoned.
    update::clear(&download_dir());
    if !installed {
        tracing::info!("not an installed copy; no automatic update checks");
        return;
    }
    slint::Timer::single_shot(FIRST_CHECK, || {
        scheduled_check();
        TIMER.with(|t| t.start(slint::TimerMode::Repeated, EVERY, scheduled_check));
    });
}

fn scheduled_check() {
    let enabled = CORE.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|core| core.settings.get().behavior.check_updates)
    });
    if enabled {
        check(None);
    }
}

/// The About page's "Check now". `report` gets the line to show under the
/// button.
pub fn check_now(report: fn(String)) {
    report(tr("settings.checking"));
    check(Some(report));
}

/// Looks for a release on a worker thread. `report` is the About page's
/// line for a check the user asked for; a scheduled check stays quiet unless
/// it finds something.
fn check(report: Option<fn(String)>) {
    if CHECKING.with(|c| c.replace(true)) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let result = update::check(CURRENT);
            let _ = slint::invoke_from_event_loop(move || {
                CHECKING.with(|c| c.set(false));
                match result {
                    Ok(Some(release)) => {
                        tracing::info!("update {} available", release.version);
                        if let Some(report) = report {
                            report(tr_with("update.title", &[("version", &release.version)]));
                        }
                        let declined = DECLINED
                            .with(|d| d.borrow().as_deref() == Some(release.version.as_str()));
                        if report.is_some() || !declined {
                            offer(release);
                        }
                    }
                    Ok(None) => {
                        tracing::info!("no update over {CURRENT}");
                        if let Some(report) = report {
                            report(tr("settings.upToDate"));
                        }
                    }
                    Err(e) => {
                        tracing::warn!("update check failed: {e}");
                        if let Some(report) = report {
                            report(tr_with(
                                "settings.checkFailed",
                                &[("error", &e.to_string())],
                            ));
                        }
                    }
                }
            });
        });
    if spawned.is_err() {
        CHECKING.with(|c| c.set(false));
    }
}

/// Opens the update window for `release`, or brings it forward.
fn offer(release: Release) {
    if let Some(same) = with(|w| w.release.version == release.version) {
        if same {
            with(|w| w.ui.window().with_winit_window(|win| win.focus_window()));
            return;
        }
        close();
    }
    let ui = match UpdateWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            tracing::error!("update window could not be built: {e}");
            return;
        }
    };
    let reveal = crate::reveal::Reveal::install(ui.window());
    let window = Rc::new(Window {
        ui,
        release,
        reveal,
        attempt: Cell::new(0),
    });
    wire(&window.ui);
    WINDOW.with(|w| *w.borrow_mut() = Some(window.clone()));
    fill(&window);
    show(&window);
}

fn fill(w: &Window) {
    let s = CORE.with(|c| c.borrow().as_ref().map(|core| core.settings.get()));
    if let Some(s) = &s {
        crate::theme::apply(&w.ui, &s.appearance.theme, &s.appearance.accent);
        w.ui.global::<crate::ui::Theme>()
            .set_reduce_motion(s.appearance.reduce_motion);
        crate::i18n::apply(&w.ui, &s.appearance.language);
    }
    w.ui.set_heading(tr_with("update.title", &[("version", &w.release.version)]).into());
    w.ui.set_current(tr_with("update.current", &[("version", CURRENT)]).into());
    w.ui.set_notes(notes(&w.release.notes).into());
}

/// Release notes as plain lines: GitHub's markdown markers are noise in a
/// text box, and a long text is cut.
fn notes(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            let l = l.trim();
            let l = l.trim_start_matches('#').trim_start();
            let l = l
                .strip_prefix("- ")
                .or_else(|| l.strip_prefix("* "))
                .map(|rest| format!("• {rest}"))
                .unwrap_or_else(|| l.to_string());
            l.replace("**", "").replace('`', "")
        })
        .collect();
    let joined = lines.join("\n").trim().to_string();
    if joined.chars().count() > 2000 {
        let cut: String = joined.chars().take(2000).collect();
        format!("{cut}…")
    } else {
        joined
    }
}

fn show(w: &Rc<Window>) {
    let hide = CORE.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|core| core.settings.get().privacy.hide_from_capture)
    });
    let shown = w.reveal.show(&w.ui, || match w.ui.show() {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("update window did not show: {e}");
            false
        }
    });
    if !shown {
        return;
    }
    crate::theme::frame(&w.ui, w.ui.global::<crate::ui::Theme>().get_light());
    // Centred on the monitor it opens on, as the settings window is.
    crate::theme::when_created(&w.ui, move |ui| {
        crate::shield::apply(ui.window(), hide);
        ui.window().with_winit_window(|win| {
            if let Some(m) = win.current_monitor() {
                let (mp, ms, ws) = (m.position(), m.size(), win.outer_size());
                win.set_outer_position(slint::winit_030::winit::dpi::PhysicalPosition::new(
                    mp.x + (ms.width as i32 - ws.width as i32) / 2,
                    mp.y + (ms.height as i32 - ws.height as i32) / 2,
                ));
            }
        });
    });
}

fn wire(ui: &UpdateWindow) {
    ui.on_start_drag(|| {
        with(|w| {
            w.ui.window().with_winit_window(|win| {
                let _ = win.drag_window();
            });
        });
    });
    ui.on_later(|| {
        if let Some(version) = with(|w| w.release.version.clone()) {
            DECLINED.with(|d| *d.borrow_mut() = Some(version));
        }
        close();
    });
    ui.on_install(|| {
        with(|w| w.install());
    });
    ui.window().on_close_requested(|| {
        slint::Timer::single_shot(Duration::from_millis(0), close);
        slint::CloseRequestResponse::HideWindow
    });
}

fn close() {
    with(|w| {
        w.attempt.set(w.attempt.get() + 1);
        let _ = w.ui.hide();
    });
    slint::Timer::single_shot(Duration::from_millis(0), || {
        WINDOW.with(|w| w.borrow_mut().take());
    });
}

impl Window {
    fn status(&self, text: &str, error: bool) {
        self.ui.set_status(SharedString::from(text));
        self.ui.set_status_is_error(error);
    }

    fn install(&self) {
        self.ui.set_phase(1);
        self.ui.set_progress(0.0);
        self.status(&tr_with("update.downloading", &[("pct", "0")]), false);
        let attempt = self.attempt.get();
        let release = self.release.clone();
        let spawned = std::thread::Builder::new()
            .name("update-download".into())
            .spawn(move || {
                let last = Cell::new(-1i64);
                let result = update::download(&release, &download_dir(), |done, total| {
                    let pct = (done * 100 / total.max(1)) as i64;
                    if last.replace(pct) != pct {
                        let _ = slint::invoke_from_event_loop(move || {
                            with(|w| {
                                if w.attempt.get() == attempt {
                                    w.ui.set_progress(pct as f32 / 100.0);
                                    w.status(
                                        &tr_with(
                                            "update.downloading",
                                            &[("pct", &pct.to_string())],
                                        ),
                                        false,
                                    );
                                }
                            });
                        });
                    }
                });
                let _ = slint::invoke_from_event_loop(move || {
                    with(|w| {
                        if w.attempt.get() == attempt {
                            w.downloaded(result);
                        }
                    });
                });
            });
        if let Err(e) = spawned {
            self.failed(&e.to_string());
        }
    }

    fn downloaded(&self, result: rebuffer_core::error::AppResult<PathBuf>) {
        let path = match result {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!("update download failed: {e}");
                self.failed(&e.to_string());
                return;
            }
        };
        tracing::info!("update downloaded to {}", path.display());
        self.ui.set_phase(2);
        self.status(&tr("update.starting"), false);
        match run_installer(&path) {
            Ok(()) => {
                tracing::info!("installer started; quitting for the update");
                // The installer replaces this exe and starts the new one (/R).
                let _ = slint::quit_event_loop();
            }
            Err(Launch::Declined) => {
                tracing::info!("update: elevation declined");
                self.ui.set_phase(0);
                self.status(&tr("update.cancelled"), false);
            }
            Err(Launch::Failed(e)) => {
                tracing::warn!("installer did not start: {e}");
                self.failed(&e);
            }
        }
    }

    fn failed(&self, error: &str) {
        self.ui.set_phase(0);
        self.status(&tr_with("update.failed", &[("error", error)]), true);
    }
}

enum Launch {
    Declined,
    Failed(String),
}

/// Runs the installer silently. The installer's manifest asks for elevation,
/// so Windows shows its consent prompt; this returns once the user has
/// answered it.
fn run_installer(path: &std::path::Path) -> Result<(), Launch> {
    use windows::core::{w, HSTRING};
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file = HSTRING::from(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: w!("/S /UPDATE /R"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // FFI: a filled-in struct whose strings outlive the call.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(Launch::Declined),
        Err(e) => Err(Launch::Failed(e.to_string())),
    }
}

/// `--snapshot <png> --window update`: the update window for a made-up
/// release, rendered to a file.
pub fn snapshot(core: Rc<Core>, spec: crate::Snapshot) {
    CORE.with(|c| *c.borrow_mut() = Some(core));
    let release = Release {
        version: "1.4.0".into(),
        notes: "## What's new\n- Hide Rebuffer from screen capture\n- **Updates** from GitHub, installed with one click\n- Shorter texts in the settings".into(),
        page: String::new(),
        asset_name: String::new(),
        asset_url: String::new(),
        size: 0,
        sha256: String::new(),
    };
    offer(release);
    with(|w| {
        if let Some(theme) = &spec.theme {
            crate::theme::apply(&w.ui, theme, "");
        }
        if let Some(lang) = &spec.lang {
            crate::i18n::apply(&w.ui, lang);
            fill_text(w);
        }
        if spec.section == 1 {
            w.ui.set_phase(1);
            w.ui.set_progress(0.42);
            w.status(&tr_with("update.downloading", &[("pct", "42")]), false);
        }
    });
    slint::Timer::single_shot(Duration::from_millis(1200), move || {
        with(|w| match w.ui.window().take_snapshot() {
            Ok(buf) => {
                let img =
                    image::RgbaImage::from_raw(buf.width(), buf.height(), buf.as_bytes().to_vec());
                match img.map(|i| i.save(&spec.path)) {
                    Some(Ok(())) => tracing::info!("snapshot saved to {}", spec.path.display()),
                    Some(Err(e)) => tracing::error!("snapshot not saved: {e}"),
                    None => tracing::error!("snapshot buffer has the wrong size"),
                }
            }
            Err(e) => tracing::error!("snapshot failed: {e}"),
        });
        let _ = slint::quit_event_loop();
    });
}

/// The strings `fill` sets, again after a language override.
fn fill_text(w: &Window) {
    w.ui.set_heading(tr_with("update.title", &[("version", &w.release.version)]).into());
    w.ui.set_current(tr_with("update.current", &[("version", CURRENT)]).into());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Renders the window with the software renderer, no native window or
    /// running app needed: `REBUFFER_RENDER=<png> [REBUFFER_LANG=ru]
    /// [REBUFFER_THEME=paper] [REBUFFER_PHASE=1] cargo test -p rebuffer
    /// render_update_window -- --ignored`.
    #[test]
    #[ignore]
    fn render_update_window() {
        use slint::platform::software_renderer::{
            MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
        };
        use slint::platform::{Platform, WindowAdapter};

        struct Offscreen(Rc<MinimalSoftwareWindow>);
        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }

        let path = std::env::var("REBUFFER_RENDER").expect("REBUFFER_RENDER=<png>");
        let lang = std::env::var("REBUFFER_LANG").unwrap_or_else(|_| "en".into());
        let theme = std::env::var("REBUFFER_THEME").unwrap_or_else(|_| "darkblue".into());
        let phase: i32 = std::env::var("REBUFFER_PHASE")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();

        let ui = UpdateWindow::new().unwrap();
        crate::theme::apply(&ui, &theme, "");
        crate::i18n::apply(&ui, &lang);
        ui.set_heading(tr_with("update.title", &[("version", "1.4.0")]).into());
        ui.set_current(tr_with("update.current", &[("version", CURRENT)]).into());
        ui.set_notes(
            notes("## What's new\n- Hide Rebuffer from screen capture\n- **Updates** from GitHub\n- Shorter texts in the settings")
                .into(),
        );
        ui.set_phase(phase);
        if phase == 1 {
            ui.set_progress(0.42);
            ui.set_status(tr_with("update.downloading", &[("pct", "42")]).into());
        }
        if phase == 3 {
            ui.set_phase(0);
            ui.set_status(tr_with("update.failed", &[("error", "network: timed out")]).into());
            ui.set_status_is_error(true);
        }
        ui.show().unwrap();
        let (w, h) = (460u32, 360u32);
        window.set_size(slint::PhysicalSize::new(w, h));
        let mut buf = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
        window.request_redraw();
        window.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });
        let bytes: Vec<u8> = buf
            .iter()
            .flat_map(|p| [p.red, p.green, p.blue, 255])
            .collect();
        image::RgbaImage::from_raw(w, h, bytes)
            .unwrap()
            .save(&path)
            .unwrap();
    }

    #[test]
    fn notes_lose_markdown_markers() {
        assert_eq!(
            notes("## New\n- **Bold** item\n* `code`\n\nPlain"),
            "New\n• Bold item\n• code\n\nPlain"
        );
    }
}
