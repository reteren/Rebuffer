use std::time::Duration;

use slint::winit_030::winit::platform::windows::{BackdropType, WindowExtWindows};
use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;

slint::slint! {
    export component Stripes inherits Window {
        no-frame: true;
        width: 640px;
        height: 420px;
        background: #ffffff;
        for i in 8: Rectangle {
            x: i * 80px;
            width: 80px;
            background: [#ff3b30, #ff9500, #ffcc00, #34c759, #00c7be, #007aff, #5856d6, #af52de][i];
        }
        Text { text: "BACKGROUND TEXT"; font-size: 48px; color: black; }
    }
    export component Glass inherits Window {
        no-frame: true;
        width: 420px;
        height: 260px;
        // --bg of the wine theme: rgba(28, 17, 20, 0.72)
        background: #1c1114b8;
        Rectangle {
            x: 20px; y: 20px; width: 180px; height: 100px; border-radius: 10px;
            background: #331e23eb;
            Text { text: "card"; color: white; font-size: 20px; }
        }
        Text { x: 20px; y: 150px; text: "Rebuffer glass test"; color: #f7e8ec; font-size: 22px; }
        Text { x: 20px; y: 200px; text: "click to close (closes itself in 20 s)"; color: #f7e8ec99; font-size: 13px; }
        TouchArea { clicked => { close-all(); } }
        callback close-all();
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let renderer = args.get(1).cloned().unwrap_or_else(|| "femtovg".into());
    let out = args.get(2).cloned().unwrap_or_else(|| "glass.png".into());
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(renderer.clone())
        .with_winit_window_attributes_hook(|a| a.with_transparent(true).with_active(false))
        .select()
        .expect("renderer");
    if out == "mem" {
        mem_phases();
        return;
    }
    let stripes = Stripes::new().unwrap();
    let glass = Glass::new().unwrap();
    stripes.show().unwrap();
    glass.show().unwrap();
    stripes.window().set_position(slint::PhysicalPosition::new(200, 200));
    glass.window().set_position(slint::PhysicalPosition::new(310, 280));
    glass.window().with_winit_window(|w| {
        w.set_system_backdrop(BackdropType::TransientWindow);
        w.set_undecorated_shadow(true);
        w.focus_window();
    });
    eprintln!("renderer {renderer}, out {out}");
    glass.on_close_all(|| {
        let _ = slint::quit_event_loop();
    });
    // Drag the glass window around to see what shows through it.
    glass.window().on_winit_window_event(|w, e| {
        use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
        if let WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } = e {
            w.with_winit_window(|w| { let _ = w.drag_window(); });
        }
        slint::winit_030::EventResult::Propagate
    });
    slint::Timer::single_shot(Duration::from_secs(20), || {
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop().unwrap();
}

/// `glass <renderer> mem`: 4 s per phase, for an outside sampler. No window,
/// then the glass window shown, then hidden, then dropped.
fn mem_phases() {
    use std::cell::RefCell;
    use std::rc::Rc;
    let held: Rc<RefCell<Option<Glass>>> = Rc::new(RefCell::new(None));
    let h = held.clone();
    slint::Timer::single_shot(Duration::from_secs(4), move || {
        let g = Glass::new().unwrap();
        g.show().unwrap();
        g.window().set_position(slint::PhysicalPosition::new(40, 40));
        g.window().with_winit_window(|w| w.set_system_backdrop(BackdropType::TransientWindow));
        *h.borrow_mut() = Some(g);
    });
    let h = held.clone();
    slint::Timer::single_shot(Duration::from_secs(8), move || {
        if let Some(g) = h.borrow().as_ref() {
            g.hide().unwrap();
        }
    });
    let h = held.clone();
    slint::Timer::single_shot(Duration::from_secs(12), move || {
        h.borrow_mut().take();
    });
    slint::Timer::single_shot(Duration::from_secs(16), || {
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop_until_quit().unwrap();
}
