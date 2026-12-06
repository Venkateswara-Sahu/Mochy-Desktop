// mochy drawn natively: opens the window and feeds it input, or renders frames headless with --snapshot and --bench; main.rs on the desktop and android_main on a phone both start here

mod audio;
mod backend;
mod canvas;
mod gfx;
#[cfg(target_os = "linux")]
mod gnome_panel;
mod images;
#[cfg(not(target_os = "android"))]
mod instance;
#[cfg(target_os = "linux")]
mod mpris;
mod pages;
mod shell;
mod system;
mod theme;
mod transport;
#[cfg(target_os = "linux")]
mod tray;
mod ui;
mod video;
mod widgets;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowAttributes, WindowId};

// the window's size and smallest size
const WINDOW_WIDTH: f32 = 1240.0;
const WINDOW_HEIGHT: f32 = 800.0;
const MIN_WIDTH: f32 = 640.0;
const MIN_HEIGHT: f32 = 540.0;

// while the window is hidden, playback is looked after this often, so the next song still starts and errors still show
const BACKGROUND_TICK: Duration = Duration::from_millis(250);

// how long an unfocused window waits before pausing decorative motion and trimming idle memory
const UNFOCUSED_RESTRICT_AFTER: Duration = Duration::from_secs(5);

// how often an idle visible window sweeps expired textures and text layouts
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

// short wait after the last frame so a gpu poll retires finished staging buffers
const POST_FRAME_POLL_DELAY: Duration = Duration::from_millis(150);

// on linux a redraw still missing this long after it was asked for means wayland stopped sending frames to a minimised window
const FRAME_STALL: Duration = Duration::from_millis(250);

// an unfocused window, or one drawn on the cpu by a software renderer, keeps animating at 30 fps instead of the screen's full rate
const CAPPED_FRAME: Duration = Duration::from_millis(33);

// how close to the window's edge the pointer has to be to resize a window that has no frame of its own
const RESIZE_EDGE: f32 = 6.0;

// two presses on the top strip this close together maximise the window
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

// how far a finger can wander and still count as a tap rather than a scroll, in scene units
const TAP_SLOP: f32 = 10.0;

// the strip along the top that drags the window anywhere no button sits, covering the full height of the floating pill
const DRAG_STRIP: f32 = 76.0;

// the keyboard's play, pause, stop and skip keys, as the shell's shortcut names
fn media_shortcut(key: &Key) -> Option<&'static str> {
    match key {
        Key::Named(NamedKey::MediaPlayPause) => Some("media_play_pause"),
        Key::Named(NamedKey::MediaPlay) => Some("media_play"),
        Key::Named(NamedKey::MediaPause) => Some("media_pause"),
        Key::Named(NamedKey::MediaStop) => Some("media_stop"),
        Key::Named(NamedKey::MediaTrackNext) => Some("media_next"),
        Key::Named(NamedKey::MediaTrackPrevious) => Some("media_prev"),
        _ => None,
    }
}

// wayland touchpads report smaller unaccelerated pixel deltas without os inertia, so scale and glide them on linux
const LINUX_PIXEL_SCROLL_SCALE: f32 = 3.3;

// a wheel or trackpad delta in scene units, whether it moves directly, and the raw trackpad travel for swipe-back
fn map_scroll_delta(delta: MouseScrollDelta, scale: f64, linux: bool) -> (f32, f32, bool, Option<(f32, f32)>) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (-x * 48.0, -y * 48.0, false, None),
        MouseScrollDelta::PixelDelta(p) => {
            let (raw_dx, raw_dy) = (-(p.x / scale) as f32, -(p.y / scale) as f32);
            if linux {
                (raw_dx * LINUX_PIXEL_SCROLL_SCALE, raw_dy * LINUX_PIXEL_SCROLL_SCALE, false, Some((raw_dx, raw_dy)))
            } else {
                (raw_dx, raw_dy, true, Some((raw_dx, raw_dy)))
            }
        }
    }
}

// the desktop start: the checks and headless modes first, then the window
pub fn run() {
    tune_allocator();
    let args: Vec<String> = std::env::args().collect();
    let gpu_prefs = gfx::GpuPrefs::from_args(&args);
    if args.iter().any(|a| a == "--audio-check") {
        if let Err(e) = audio_check(&gpu_prefs) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--snapshot" || a == "--bench") {
        if let Err(e) = headless(&args, &gpu_prefs) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(not(target_os = "android"))]
    let instance = {
        let wait_for_release = args.iter().any(|a| a == "--wait-instance");
        match instance::acquire(&mochy_core::profiles::base_dir(), wait_for_release) {
            instance::Outcome::Primary(guard) => Some(guard),
            instance::Outcome::Secondary => return,
        }
    };
    diag::init();
    run_window(
        EventLoop::with_user_event().build(),
        gpu_prefs,
        #[cfg(not(target_os = "android"))]
        instance,
    );
}

// android hands over its activity, which the event loop has to be built around, and a private folder for the library and caches
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    use winit::platform::android::EventLoopBuilderExtAndroid;
    if let Some(dir) = app.internal_data_path() {
        std::env::set_var("MOCHY_DATA_DIR", &dir);
        std::env::set_var("TMPDIR", dir.join("cache"));
        let _ = std::fs::create_dir_all(dir.join("cache"));
    }
    diag::init();
    run_window(EventLoop::with_user_event().with_android_app(app).build(), gfx::GpuPrefs::default());
}

fn run_window(
    event_loop: Result<EventLoop<()>, winit::error::EventLoopError>,
    gpu_prefs: gfx::GpuPrefs,
    #[cfg(not(target_os = "android"))] mut instance: Option<instance::Guard>,
) {
    let event_loop = match event_loop {
        Ok(l) => l,
        Err(e) => {
            diag::fatal(&format!("Couldn't start the window system ({e})."));
            std::process::exit(1);
        }
    };
    let proxy = Arc::new(Mutex::new(event_loop.create_proxy()));
    #[cfg(not(target_os = "android"))]
    let pending_raise: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    #[cfg(not(target_os = "android"))]
    if let Some(guard) = instance.as_mut() {
        let slot = pending_raise.clone();
        let wake_proxy = proxy.clone();
        guard.listen(move |token| {
            if let Ok(mut pending) = slot.lock() {
                *pending = Some(token);
            }
            if let Ok(p) = wake_proxy.lock() {
                let _ = p.send_event(());
            }
        });
    }
    let mut app = App {
        running: None,
        proxy,
        gpu_prefs,
        #[cfg(not(target_os = "android"))]
        pending_raise,
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        diag::log(&format!("The window closed unexpectedly ({e})."));
        eprintln!("The window closed unexpectedly ({e}).");
    }
}

struct App {
    running: Option<Running>,
    // how the backend's thread nudges the window when an answer lands
    proxy: Arc<Mutex<EventLoopProxy<()>>>,
    gpu_prefs: gfx::GpuPrefs,
    // set by the single-instance listener when a second launch asks to bring this window forward
    #[cfg(not(target_os = "android"))]
    pending_raise: Arc<Mutex<Option<Option<String>>>>,
}

struct Running {
    // none while the window is hidden to the tray on wayland, which can only hide a window by destroying it
    window: Option<Arc<Window>>,
    // none while android has the app in the background and has taken the window away
    surface: Option<wgpu::Surface<'static>>,
    config: wgpu::SurfaceConfiguration,
    gpu: gfx::Gpu,
    // no graphics card was usable, so every frame is drawn by the cpu (llvmpipe and friends)
    software: bool,
    renderer: gfx::Renderer,
    text: gfx::TextSystem,
    scene: gfx::Scene,
    ui: ui::Ui,
    shell: shell::Shell,
    modifiers: ModifiersState,
    started: Instant,
    last_frame: Instant,
    os_occluded: bool,
    surface_occluded: bool,
    minimized: bool,
    focused: bool,
    unfocused_since: Option<Instant>,
    bg_trimmed: bool,
    unfocused_trimmed: bool,
    // set when input or backend replies land, or when animations want another frame right away
    dirty: bool,
    next_wake: Option<Instant>,
    // when the hidden-window playback tick runs next
    next_background: Option<Instant>,
    // when a redraw was asked for that hasn't arrived, and whether it waited so long the window counts as hidden
    redraw_pending_since: Option<Instant>,
    frame_stalled: bool,
    post_frame_poll: Option<Instant>,
    next_idle_sweep: Option<Instant>,
    // the resize edge under the pointer on a frameless window, and when and where the top strip was last pressed
    edge: Option<ResizeDirection>,
    chrome_pressed: Option<(Instant, (f32, f32))>,
    close_requested: bool,
    #[cfg(target_os = "linux")]
    tray: TrayWindow,
    // the finger on the glass, on a touch screen
    finger: Option<Finger>,
    // tells macos the app is busy while music plays, so a hidden window isn't put to sleep
    #[cfg(target_os = "macos")]
    awake: mac_activity::Awake,
}

// the window hidden to the tray, and its size and maximised state for bringing it back the way it was
#[cfg(target_os = "linux")]
#[derive(Default)]
struct TrayWindow {
    hidden: bool,
    // a show waiting for the event loop, which is the only thing that can build a new window, with the tray's activation token
    pending_show: Option<Option<String>>,
    size: Option<LogicalSize<f32>>,
    maximized: bool,
}

// where a finger went down and was last seen, and whether it has turned into a scroll
#[derive(Clone, Copy)]
struct Finger {
    id: u64,
    from: (f32, f32),
    last: (f32, f32),
    scrolling: bool,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(r) = &mut self.running {
            // android takes the drawing surface away while the app is in the background and hands a new one back here
            if let Err(e) = r.attach_surface() {
                eprintln!("{e}");
            }
            return;
        }
        let proxy = self.proxy.clone();
        let wake: backend::Wake = Arc::new(move || {
            if let Ok(p) = proxy.lock() {
                let _ = p.send_event(());
            }
        });
        match Running::open(event_loop, wake, &self.gpu_prefs) {
            Ok(r) => self.running = Some(r),
            Err(e) => {
                diag::fatal(&e);
                event_loop.exit();
            }
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(r) = &mut self.running {
            r.detach_surface();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(r) = &mut self.running else { return };
        // events still queued for a window the tray destroyed are dropped
        let Some(window) = r.window.clone().filter(|w| w.id() == id) else { return };
        let scale = window.scale_factor();
        match event {
            WindowEvent::CloseRequested => {
                if !r.close_to_tray() {
                    event_loop.exit();
                }
            }
            WindowEvent::Moved(_) => r.chrome_pressed = None,
            WindowEvent::Resized(size) => {
                if size.width == 0 || size.height == 0 {
                    r.minimized = true;
                    r.sync_background_state();
                } else {
                    r.minimized = window.is_minimized().unwrap_or(false);
                    r.surface_occluded = false;
                    r.resize(size.width, size.height);
                    r.sync_background_state();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let size = window.inner_size();
                if size.width == 0 || size.height == 0 {
                    r.minimized = true;
                    r.sync_background_state();
                } else {
                    r.minimized = window.is_minimized().unwrap_or(false);
                    r.surface_occluded = false;
                    r.resize(size.width, size.height);
                    r.sync_background_state();
                }
            }
            WindowEvent::Occluded(hidden) => {
                r.os_occluded = hidden;
                if !hidden {
                    r.surface_occluded = false;
                    r.dirty = true;
                }
                r.sync_background_state();
            }
            WindowEvent::Focused(focused) => {
                r.focused = focused;
                if focused {
                    #[cfg(target_os = "linux")]
                    r.shell.set_tray_window_visible(true);
                    r.unfocused_since = None;
                    r.surface_occluded = false;
                    r.os_occluded = false;
                    let size = window.inner_size();
                    if size.width > 0 && size.height > 0 && window.is_minimized() != Some(true) {
                        r.minimized = false;
                    }
                    r.dirty = true;
                } else {
                    r.unfocused_since = Some(Instant::now());
                }
                r.sync_background_state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = ((position.x / scale) as f32, (position.y / scale) as f32);
                r.surface_occluded = false;
                r.ui.input.moved(x, y);
                r.update_edge(x, y);
                r.dirty = true;
            }
            WindowEvent::CursorLeft { .. } => {
                r.ui.input.left();
                r.dirty = true;
            }
            // ctrl-click is the mac's right click
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } if cfg!(target_os = "macos") && r.modifiers.control_key() => {
                r.ui.input.secondary = true;
                r.dirty = true;
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } => {
                r.ui.input.secondary = true;
                r.dirty = true;
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Back, .. } => {
                r.ui.input.back = true;
                r.dirty = true;
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                let down = state == ElementState::Pressed;
                let fullscreen = window.fullscreen().is_some();
                let pointer = r.ui.input.pointer;
                let on_chrome = !fullscreen
                    && !cfg!(target_os = "android")
                    && pointer.is_some_and(|(x, y)| {
                        let top_chrome = [
                            ui::id("win-min"),
                            ui::id("win-max"),
                            ui::id("win-close"),
                            ui::id("corner-logo"),
                            ui::id("corner-toggle"),
                            ui::id("artist-back"),
                            ui::id("collection-back"),
                            ui::id("pane-tab-queue"),
                            ui::id("pane-tab-lyrics"),
                            ui::id("pane-close"),
                        ];
                        (y < DRAG_STRIP && !r.ui.over_interactive_at(x, y)) || (y < 22.0 && !r.ui.over_any_of(x, y, &top_chrome))
                    });
                let edge = r.edge.filter(|_| down && !fullscreen);
                if let Some(edge) = edge {
                    let _ = window.drag_resize_window(edge);
                } else if down && on_chrome {
                    let pos = pointer.unwrap_or((0.0, 0.0));
                    // a second quick press in the same spot maximises, while a drag resets chrome_pressed on window move
                    let double = r.chrome_pressed.is_some_and(|(at, prev)| {
                        at.elapsed() < DOUBLE_CLICK && (pos.0 - prev.0).hypot(pos.1 - prev.1) < 6.0
                    });
                    if double && !cfg!(target_os = "macos") {
                        r.chrome_pressed = None;
                        window.set_maximized(!window.is_maximized());
                    } else {
                        r.chrome_pressed = Some((Instant::now(), pos));
                        let _ = window.drag_window();
                    }
                } else {
                    r.ui.input.button(down);
                }
                r.dirty = true;
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy, direct, swipe) = map_scroll_delta(delta, scale, cfg!(target_os = "linux"));
                if let Some((sx, sy)) = swipe {
                    r.ui.input.swiped(sx, sy);
                }
                // a plain mouse wheel moves shelves sideways while shift is held, like in a browser
                let (dx, dy) = if r.modifiers.shift_key() && dx == 0.0 { (dy, 0.0) } else { (dx, dy) };
                r.ui.input.scrolled(dx, dy, direct);
                r.dirty = true;
            }
            WindowEvent::Touch(touch) => r.touch(touch, scale),
            WindowEvent::ModifiersChanged(m) => r.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                // f11 on desktop and ctrl+cmd+f on mac toggle real os fullscreen even while typing in a field
                if !event.repeat && !cfg!(target_os = "android") {
                    let toggle_fs = match &event.logical_key {
                        Key::Named(NamedKey::F11) => true,
                        Key::Character(c) if cfg!(target_os = "macos") && r.modifiers.super_key() && r.modifiers.control_key() && c.eq_ignore_ascii_case("f") => true,
                        _ => false,
                    };
                    if toggle_fs {
                        toggle_fullscreen(&window);
                        r.dirty = true;
                        return;
                    }
                }
                // media keys work even while typing in a field, like they do in every other player
                if let Some(media) = media_shortcut(&event.logical_key) {
                    if !event.repeat && r.shell.shortcut(media, false, false) {
                        r.dirty = true;
                    }
                    return;
                }
                // the mac's command key, ctrl everywhere else
                let cmd = if cfg!(target_os = "macos") { r.modifiers.super_key() } else { r.modifiers.control_key() };
                if r.ui.has_focus() {
                    match &event.logical_key {
                        Key::Named(NamedKey::Backspace) => {
                            r.ui.input.backspace = true;
                            r.dirty = true;
                            return;
                        }
                        Key::Named(NamedKey::Enter) => {
                            r.ui.input.enter = true;
                            r.dirty = true;
                            return;
                        }
                        Key::Named(NamedKey::Escape) => {
                            r.ui.input.escape = true;
                            r.dirty = true;
                            return;
                        }
                        Key::Character(c) if cmd && c.eq_ignore_ascii_case("v") => {
                            r.ui.input.paste = true;
                            r.dirty = true;
                            return;
                        }
                        Key::Character(c) if cmd && c == "," && !event.repeat => {
                            r.ui.blur();
                            if r.shell.shortcut(",", true, r.modifiers.alt_key()) {
                                r.dirty = true;
                            }
                            return;
                        }
                        _ => {}
                    }
                    if !cmd && !r.modifiers.alt_key() {
                        if let Some(txt) = event.text.as_deref() {
                            if !txt.is_empty() && !txt.chars().all(char::is_control) {
                                r.ui.input.typed.push_str(txt);
                                r.dirty = true;
                            }
                        }
                    }
                    return;
                }
                if event.repeat {
                    return;
                }
                let key = match &event.logical_key {
                    Key::Character(c) => c.to_lowercase(),
                    Key::Named(NamedKey::Space) => " ".to_string(),
                    Key::Named(NamedKey::ArrowRight) => "right".to_string(),
                    Key::Named(NamedKey::ArrowLeft) => "left".to_string(),
                    Key::Named(NamedKey::Escape) => "escape".to_string(),
                    _ => return,
                };
                if r.shell.shortcut(&key, cmd, r.modifiers.alt_key()) {
                    r.dirty = true;
                }
            }
            WindowEvent::RedrawRequested => {
                r.redraw_pending_since = None;
                r.frame_stalled = false;
                let size = window.inner_size();
                if size.width > 0 && size.height > 0 && window.is_minimized() != Some(true) {
                    r.minimized = false;
                    if !r.os_occluded {
                        r.surface_occluded = false;
                    }
                }
                r.sync_background_state();
                if !r.is_hidden() {
                    r.frame();
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        if let Some(r) = &mut self.running {
            r.dirty = true;
            if !r.is_hidden() {
                r.queue_redraw();
            }
        }
    }

    // only redraws while something is moving, on input, or when a scheduled tick (hero turn, progress bar) comes due
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(r) = &mut self.running else { return };
        if r.close_requested {
            event_loop.exit();
            return;
        }
        #[cfg(target_os = "macos")]
        r.awake.set(r.shell.playing());
        let now = Instant::now();
        if cfg!(target_os = "linux") && !r.frame_stalled && r.redraw_pending_since.is_some_and(|at| now.saturating_duration_since(at) >= FRAME_STALL) {
            r.frame_stalled = true;
        }
        r.sync_background_state();
        #[cfg(not(target_os = "android"))]
        if let Some(token) = self.pending_raise.lock().ok().and_then(|mut p| p.take()) {
            r.raise_window(event_loop, token);
        }
        #[cfg(target_os = "linux")]
        if let Some(token) = r.tray.pending_show.take() {
            r.show_window(event_loop, token);
        }
        if r.is_hidden() {
            // nothing is drawn, but backend replies and playback keep moving while hidden
            if r.dirty || (r.shell.needs_background() && r.next_background.is_none_or(|at| now >= at)) {
                r.dirty = false;
                r.shell.background(r.started.elapsed().as_secs_f32());
                r.apply_window_request();
                if r.close_requested {
                    event_loop.exit();
                    return;
                }
                r.next_background = r.shell.needs_background().then_some(now + BACKGROUND_TICK);
            }
            if !r.is_hidden() || r.show_pending() {
                // the tray or mpris asked for the window back while it was hidden, so go round again and show it
                event_loop.set_control_flow(ControlFlow::Poll);
                return;
            }
            if r.shell.needs_background() {
                event_loop.set_control_flow(ControlFlow::WaitUntil(r.next_background.unwrap_or(now + BACKGROUND_TICK)));
            } else {
                r.next_background = None;
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            return;
        }
        if r.post_frame_poll.is_some_and(|at| now >= at) {
            r.post_frame_poll = None;
            r.poll_gpu_nonblocking();
        }
        if r.next_idle_sweep.is_some_and(|at| now >= at) {
            r.next_idle_sweep = None;
            let freed_pool = r.renderer.sweep_idle(&r.gpu);
            let freed_text = r.text.sweep_idle();
            let freed_img = r.shell.sweep_idle(&mut r.renderer);
            if freed_pool || freed_img {
                r.poll_gpu_nonblocking();
            }
            if freed_pool || freed_text || freed_img {
                os_trim_memory();
            }
        }
        let due = r.next_wake.is_some_and(|at| now >= at);
        if r.dirty || due {
            r.dirty = false;
            r.next_wake = None;
            r.queue_redraw();
            // linux wakes once more to notice a redraw the compositor never delivers
            match r.redraw_pending_since.filter(|_| cfg!(target_os = "linux")) {
                Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at + FRAME_STALL)),
                None => event_loop.set_control_flow(ControlFlow::Wait),
            }
            return;
        }
        let mut soonest = r.next_wake;
        let mut push = |at: Instant| {
            soonest = Some(match soonest {
                Some(cur) => cur.min(at),
                None => at,
            });
        };
        if let Some(at) = r.post_frame_poll {
            push(at);
        }
        if let Some(at) = r.redraw_pending_since.filter(|_| cfg!(target_os = "linux")) {
            push(at + FRAME_STALL);
        }
        if !r.focused && !r.unfocused_trimmed && r.shell.background_restriction() {
            if let Some(since) = r.unfocused_since {
                push(since + UNFOCUSED_RESTRICT_AFTER);
            }
        }
        if r.renderer.has_idle_pool() || r.text.has_cached_layouts() || r.shell.has_cached_images() {
            let at = *r.next_idle_sweep.get_or_insert(now + IDLE_SWEEP_INTERVAL);
            push(at);
        } else {
            r.next_idle_sweep = None;
        }
        match soonest {
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

impl Running {
    fn open(event_loop: &ActiveEventLoop, wake: backend::Wake, gpu_prefs: &gfx::GpuPrefs) -> Result<Self, String> {
        let attrs = window_attributes();
        let window = Arc::new(event_loop.create_window(attrs).map_err(|e| format!("Couldn't open the window ({e})."))?);
        #[cfg(target_os = "macos")]
        style_macos_window(&window);
        let (gpu, surface) = gfx::Gpu::open_window(window.clone(), gpu_prefs, Arc::new(diag::log))?;

        let caps = surface.get_capabilities(&gpu.adapter);
        let format = pick_surface_format(&caps).ok_or("This window can't be drawn into.")?;
        let color_space = pick_color_space(&caps, format);
        let alpha_mode = pick_alpha_mode(&caps);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &config);
        diag::log(&format!("surface ready: {:?} {:?} {:?}", format, color_space, alpha_mode));

        let text = gfx::TextSystem::new_fast(wake.clone());
        let mut renderer = gfx::Renderer::new(&gpu, &text);
        let shell = shell::Shell::new(&gpu, &mut renderer, wake)?;
        #[cfg(target_os = "linux")]
        let shell = {
            let mut shell = shell;
            shell.start_mpris();
            shell.start_tray();
            shell
        };
        Ok(Self {
            window: Some(window),
            surface: Some(surface),
            config,
            software: gpu.adapter.get_info().device_type == wgpu::DeviceType::Cpu,
            gpu,
            renderer,
            text,
            scene: gfx::Scene::new(),
            ui: ui::Ui::new(),
            shell,
            modifiers: ModifiersState::empty(),
            started: Instant::now(),
            last_frame: Instant::now(),
            os_occluded: false,
            surface_occluded: false,
            minimized: false,
            focused: true,
            unfocused_since: None,
            bg_trimmed: false,
            unfocused_trimmed: false,
            dirty: true,
            next_wake: None,
            next_background: None,
            redraw_pending_since: None,
            frame_stalled: false,
            post_frame_poll: None,
            next_idle_sweep: None,
            edge: None,
            chrome_pressed: None,
            close_requested: false,
            #[cfg(target_os = "linux")]
            tray: TrayWindow::default(),
            finger: None,
            #[cfg(target_os = "macos")]
            awake: mac_activity::Awake::default(),
        })
    }

    fn is_hidden(&self) -> bool {
        #[cfg(target_os = "linux")]
        let in_tray = self.tray.hidden;
        #[cfg(not(target_os = "linux"))]
        let in_tray = false;
        self.window.is_none() || self.surface.is_none() || self.os_occluded || self.surface_occluded || self.minimized || self.frame_stalled || in_tray
    }

    // a tray show waiting for the event loop, which is the only thing that can build a window
    fn show_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        let pending = self.tray.pending_show.is_some();
        #[cfg(not(target_os = "linux"))]
        let pending = false;
        pending
    }

    fn poll_gpu_nonblocking(&self) {
        #[cfg(target_os = "macos")]
        objc2::rc::autoreleasepool(|_| {
            let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        });
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        }
    }

    // keeps background restriction in step with visibility and focus across windows, linux and macos
    fn sync_background_state(&mut self) {
        if self.is_hidden() {
            self.shell.set_hidden(true);
            if !self.bg_trimmed && self.shell.background_restriction() {
                self.bg_trimmed = true;
                self.unfocused_trimmed = true;
                self.post_frame_poll = None;
                self.next_idle_sweep = None;
                self.next_wake = None;
                self.shell.enter_background(&mut self.renderer);
                self.renderer.trim_background(&self.gpu);
                self.text.trim_background();
                self.scene.trim_background();
                self.ui.trim_background();
                os_trim_memory();
            }
            return;
        }
        if self.bg_trimmed || self.shell.is_hidden() {
            self.bg_trimmed = false;
            self.shell.set_hidden(false);
            self.dirty = true;
        }
        if !self.focused && self.shell.background_restriction() {
            if !self.unfocused_trimmed && self.unfocused_since.is_some_and(|at| at.elapsed() >= UNFOCUSED_RESTRICT_AFTER) {
                self.unfocused_trimmed = true;
                self.shell.trim_unfocused(&mut self.renderer);
                self.renderer.clear_pool(&self.gpu);
                self.text.trim_soft();
                os_trim_memory();
                self.dirty = true;
            }
        } else if self.unfocused_trimmed || self.shell.is_restricted() {
            self.unfocused_trimmed = false;
            self.shell.set_restricted(false);
            self.dirty = true;
        }
    }

    // the surface goes before android destroys the window under it; the music carries on in the background
    fn detach_surface(&mut self) {
        self.surface = None;
        self.sync_background_state();
    }

    fn attach_surface(&mut self) -> Result<(), String> {
        let Some(window) = self.window.clone() else { return Ok(()) };
        if self.surface.is_some() {
            return Ok(());
        }
        let surface = self.gpu.instance.create_surface(window.clone()).map_err(|e| format!("Couldn't draw into the window ({e})."))?;
        let size = window.inner_size();
        self.config.width = size.width.max(1);
        self.config.height = size.height.max(1);
        surface.configure(&self.gpu.device, &self.config);
        self.surface = Some(surface);
        self.os_occluded = false;
        self.surface_occluded = false;
        self.minimized = false;
        self.sync_background_state();
        self.dirty = true;
        self.queue_redraw();
        Ok(())
    }

    // a phone has fingers instead of a mouse: a tap clicks where it lands, and a finger that travels scrolls what's under it
    fn touch(&mut self, touch: winit::event::Touch, scale: f64) {
        use winit::event::TouchPhase;
        let at = ((touch.location.x / scale) as f32, (touch.location.y / scale) as f32);
        match touch.phase {
            TouchPhase::Started if self.finger.is_none() => {
                self.finger = Some(Finger { id: touch.id, from: at, last: at, scrolling: false });
                self.ui.input.moved(at.0, at.1);
            }
            TouchPhase::Moved => {
                let Some(finger) = self.finger.as_mut().filter(|f| f.id == touch.id) else { return };
                if !finger.scrolling && (at.0 - finger.from.0).hypot(at.1 - finger.from.1) > TAP_SLOP {
                    finger.scrolling = true;
                }
                if finger.scrolling {
                    self.ui.input.scrolled(finger.last.0 - at.0, finger.last.1 - at.1, true);
                }
                finger.last = at;
            }
            TouchPhase::Ended if self.finger.is_some_and(|f| f.id == touch.id) => {
                let tapped = self.finger.take().is_some_and(|f| !f.scrolling);
                // down and up in the same frame is a click, the same as a quick mouse click
                if tapped {
                    self.ui.input.moved(at.0, at.1);
                    self.ui.input.button(true);
                    self.ui.input.button(false);
                }
            }
            TouchPhase::Cancelled => self.finger = None,
            _ => return,
        }
        self.dirty = true;
        self.queue_redraw();
    }

    // a frameless window resizes from its edges, the pointer changes over them and a press there starts the resize
    fn update_edge(&mut self, x: f32, y: f32) {
        let Some(window) = self.window.clone() else { return };
        // the maximised and fullscreen flags are read once a frame so mouse moves never query the display server
        if cfg!(target_os = "macos") || cfg!(target_os = "android") || self.shell.maximized || self.shell.fullscreen {
            if self.edge.take().is_some() {
                window.set_cursor(CursorIcon::Default);
            }
            return;
        }
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        let (w, h) = (size.width as f32 / scale, size.height as f32 / scale);
        let (left, right, top, bottom) = (x < RESIZE_EDGE, x > w - RESIZE_EDGE, y < RESIZE_EDGE, y > h - RESIZE_EDGE);
        let edge = match (left, right, top, bottom) {
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (_, true, true, _) => Some(ResizeDirection::NorthEast),
            (true, _, _, true) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, ..) => Some(ResizeDirection::West),
            (_, true, ..) => Some(ResizeDirection::East),
            (_, _, true, _) => Some(ResizeDirection::North),
            (.., true) => Some(ResizeDirection::South),
            _ => None,
        };
        if edge != self.edge {
            self.edge = edge;
            let cursor = match edge {
                Some(ResizeDirection::West | ResizeDirection::East) => CursorIcon::EwResize,
                Some(ResizeDirection::North | ResizeDirection::South) => CursorIcon::NsResize,
                Some(ResizeDirection::NorthWest | ResizeDirection::SouthEast) => CursorIcon::NwseResize,
                Some(ResizeDirection::NorthEast | ResizeDirection::SouthWest) => CursorIcon::NeswResize,
                None => CursorIcon::Default,
            };
            window.set_cursor(cursor);
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        if let Some(surface) = &self.surface {
            surface.configure(&self.gpu.device, &self.config);
        }
        self.dirty = true;
        self.queue_redraw();
    }

    // asks for a frame and remembers when, so a compositor that never sends it can be noticed
    fn queue_redraw(&mut self) {
        let Some(window) = &self.window else { return };
        self.redraw_pending_since.get_or_insert_with(Instant::now);
        window.request_redraw();
    }

    fn frame(&mut self) {
        #[cfg(target_os = "macos")]
        objc2::rc::autoreleasepool(|_| self.frame_inner());
        #[cfg(not(target_os = "macos"))]
        self.frame_inner();
    }

    fn frame_inner(&mut self) {
        let Some(window) = self.window.clone().filter(|_| !self.is_hidden()) else { return };
        let size = window.inner_size();
        // skip drawing before any queue writes when minimised so staging buffers never pile up
        if size.width == 0 || size.height == 0 || window.is_minimized() == Some(true) {
            self.minimized = true;
            self.sync_background_state();
            return;
        }
        // acquire the swapchain image before pumping textures so occluded or lost frames never leak staging writes
        let (frame, suboptimal) = match self.surface.as_ref().map(|s| s.get_current_texture()) {
            Some(wgpu::CurrentSurfaceTexture::Success(t)) => (t, false),
            Some(wgpu::CurrentSurfaceTexture::Suboptimal(t)) => (t, true),
            Some(wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost) => {
                if let Some(surface) = &self.surface {
                    surface.configure(&self.gpu.device, &self.config);
                }
                self.dirty = true;
                return;
            }
            Some(wgpu::CurrentSurfaceTexture::Occluded) => {
                self.surface_occluded = true;
                self.sync_background_state();
                return;
            }
            Some(wgpu::CurrentSurfaceTexture::Timeout) => {
                if !self.focused {
                    self.surface_occluded = true;
                    self.sync_background_state();
                }
                return;
            }
            _ => return,
        };

        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        let time = self.started.elapsed().as_secs_f32();

        if self.text.poll_fonts() {
            self.dirty = true;
        }
        self.shell.pump(&self.gpu, &mut self.renderer);
        let scale = window.scale_factor() as f32;
        let (lw, lh) = (size.width as f32 / scale, size.height as f32 / scale);
        self.scene.begin(lw, lh, scale);
        self.ui.begin(time, dt);
        self.shell.frame(&mut self.ui, &mut self.scene, &mut self.text, time);
        let ui_moving = self.ui.end();

        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let target = Some((&view, self.config.format, self.config.color_space));
        self.renderer.render(&self.gpu, &mut self.scene, &mut self.text, size.width, size.height, target);
        drop(view);
        window.pre_present_notify();
        self.gpu.queue.present(frame);
        if suboptimal {
            self.config.width = size.width.max(1);
            self.config.height = size.height.max(1);
            if let Some(surface) = &self.surface {
                surface.configure(&self.gpu.device, &self.config);
            }
        }
        self.shell.end_frame(&mut self.renderer);
        let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        self.post_frame_poll = Some(Instant::now() + POST_FRAME_POLL_DELAY);
        self.shell.maximized = window.is_maximized();
        self.shell.fullscreen = window.fullscreen().is_some();
        self.apply_window_request();

        if self.is_hidden() {
            self.dirty = false;
            self.next_wake = None;
            return;
        }

        if self.close_requested {
            self.dirty = true;
            self.next_wake = None;
            return;
        }
        let delay = if ui_moving { Some(Duration::ZERO) } else { self.shell.next_wakeup(&self.ui, lh, time) };
        match delay {
            // lyrics ask for every frame even while unfocused, so the cap counts from when this frame started
            Some(delay) if delay.is_zero() => match self.frame_cap() {
                Some(cap) => self.next_wake = Some(now + cap),
                None => {
                    self.dirty = true;
                    self.next_wake = None;
                }
            },
            Some(delay) => self.next_wake = Some(Instant::now() + delay),
            None => self.next_wake = None,
        }
    }

    // how often live motion may draw when it shouldn't run at the screen's full rate, none when it can
    fn frame_cap(&self) -> Option<Duration> {
        (self.software || self.shell.is_restricted()).then_some(CAPPED_FRAME)
    }

    // carries out what the shell asked of the window, from a button, a shortcut, the tray or mpris
    fn apply_window_request(&mut self) {
        let Some(request) = self.shell.window_request.take() else { return };
        match (request, self.window.clone()) {
            (shell::WindowRequest::Close, _) => {
                if !self.close_to_tray() {
                    self.close_requested = true;
                }
            }
            (shell::WindowRequest::Quit, _) => self.close_requested = true,
            #[cfg(target_os = "linux")]
            (shell::WindowRequest::Hide, _) => self.hide_to_tray(),
            #[cfg(target_os = "linux")]
            (shell::WindowRequest::Show, _) => self.tray.pending_show = Some(self.shell.take_tray_activation_token()),
            // the rest come from buttons drawn on the window, so there's always one to act on
            (_, None) => {}
            (shell::WindowRequest::Minimize, Some(window)) => window.set_minimized(true),
            (shell::WindowRequest::ToggleMaximize, Some(window)) => {
                if window.fullscreen().is_some() {
                    window.set_fullscreen(None);
                } else {
                    window.set_maximized(!window.is_maximized());
                }
            }
            (shell::WindowRequest::ToggleFullscreen, Some(window)) => toggle_fullscreen(&window),
            (shell::WindowRequest::ExitFullscreen, Some(window)) => window.set_fullscreen(None),
        }
    }

    // closing hides the window to the tray instead when that's turned on, true when it did
    fn close_to_tray(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if self.shell.should_close_to_tray() {
            self.hide_to_tray();
            return true;
        }
        false
    }

    // brings the existing window back to the front when a second launch hands off to this one
    #[cfg(not(target_os = "android"))]
    fn raise_window(&mut self, event_loop: &ActiveEventLoop, token: Option<String>) {
        #[cfg(target_os = "linux")]
        {
            self.show_window(event_loop, token);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (event_loop, token);
            if let Some(window) = self.window.clone() {
                window.set_visible(true);
                window.set_minimized(false);
                window.focus_window();
                self.minimized = false;
                self.os_occluded = false;
                self.surface_occluded = false;
                self.sync_background_state();
                self.dirty = true;
                self.queue_redraw();
            }
        }
    }

    // hides the window and keeps the music going, and wayland, which can't hide a window, has it destroyed and rebuilt on show
    #[cfg(target_os = "linux")]
    fn hide_to_tray(&mut self) {
        let Some(window) = self.window.take() else { return };
        self.remember_window(&window);
        self.edge = None;
        self.chrome_pressed = None;
        self.modifiers = ModifiersState::empty();
        self.redraw_pending_since = None;
        self.frame_stalled = false;
        self.next_wake = None;
        self.tray.hidden = true;
        if is_wayland(&window) {
            // the surface goes first so wgpu lets go of the wayland surface before the window under it is destroyed
            self.surface = None;
        } else {
            window.set_visible(false);
            self.window = Some(window);
        }
        self.sync_background_state();
        self.shell.set_tray_window_visible(false);
    }

    // brings the window back from the tray or a minimise, building a new one where wayland's had to go
    #[cfg(target_os = "linux")]
    fn show_window(&mut self, event_loop: &ActiveEventLoop, token: Option<String>) {
        if let Some(window) = self.window.clone() {
            let wayland = is_wayland(&window);
            // a minimised wayland window can't take focus, but a new one carrying the tray's activation token can
            if !(wayland && self.frame_stalled && token.is_some()) {
                window.set_visible(true);
                window.set_minimized(false);
                window.focus_window();
                if wayland {
                    window.request_user_attention(Some(winit::window::UserAttentionType::Critical));
                }
                self.shown();
                return;
            }
            self.remember_window(&window);
            self.surface = None;
            self.window = None;
        }
        let mut attrs = window_attributes().with_maximized(self.tray.maximized);
        if let Some(size) = self.tray.size {
            attrs = attrs.with_inner_size(size);
        }
        if let Some(token) = token {
            use winit::platform::startup_notify::WindowAttributesExtStartupNotify;
            attrs = attrs.with_activation_token(winit::window::ActivationToken::from_raw(token));
        }
        match event_loop.create_window(attrs) {
            Ok(window) => self.window = Some(Arc::new(window)),
            Err(e) => return diag::log(&format!("couldn't bring the window back ({e})")),
        }
        if let Err(e) = self.attach_surface() {
            diag::log(&e);
        }
        self.last_frame = Instant::now();
        self.shown();
    }

    // the window is on screen again, so drawing picks up where it left off
    #[cfg(target_os = "linux")]
    fn shown(&mut self) {
        self.tray.hidden = false;
        self.minimized = false;
        self.os_occluded = false;
        self.surface_occluded = false;
        self.frame_stalled = false;
        self.redraw_pending_since = None;
        self.sync_background_state();
        self.shell.set_tray_window_visible(true);
        self.dirty = true;
        self.queue_redraw();
    }

    // the size and maximised state to rebuild the window with, the unmaximised size so restoring later still works
    #[cfg(target_os = "linux")]
    fn remember_window(&mut self, window: &Window) {
        self.tray.maximized = window.is_maximized();
        let size = window.inner_size();
        if !self.tray.maximized && size.width > 0 && size.height > 0 {
            let scale = window.scale_factor();
            self.tray.size = Some(LogicalSize::new((size.width as f64 / scale) as f32, (size.height as f64 / scale) as f32));
        }
    }
}

// asks the os allocator to hand back freed heap pages when entering the background
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn os_trim_memory() {
    extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    unsafe {
        let _ = malloc_trim(0);
    }
}

// asks windows to trim unused working set pages while minimised or unfocused
#[cfg(target_os = "windows")]
fn os_trim_memory() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn SetProcessWorkingSetSize(process: *mut core::ffi::c_void, min_size: usize, max_size: usize) -> i32;
    }
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(any(target_os = "windows", all(target_os = "linux", target_env = "gnu"))))]
fn os_trim_memory() {}

// glibc gives every busy thread its own heap and holds on to big freed buffers, so ram on linux climbed far past what the app was really using
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_allocator() {
    const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
    const M_ARENA_MAX: std::ffi::c_int = -8;
    extern "C" {
        fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }
    // two heaps for the whole app, and covers, video frames and songs past 256 kib get their own mapping that goes straight back on free
    unsafe {
        let _ = mallopt(M_ARENA_MAX, 2);
        let _ = mallopt(M_MMAP_THRESHOLD, 256 * 1024);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune_allocator() {}

// wayland has an xdg toplevel behind every window, x11 never does
#[cfg(target_os = "linux")]
fn is_wayland(window: &Window) -> bool {
    use winit::platform::wayland::WindowExtWayland;
    window.xdg_toplevel().is_some()
}

// the window's look on each system, the same for the first window and one rebuilt after the tray hid it
fn window_attributes() -> WindowAttributes {
    let attrs = Window::default_attributes()
        .with_title("Mochy")
        .with_inner_size(LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT))
        .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT));
    // the mac keeps its own traffic lights, sitting on top of our content
    #[cfg(target_os = "macos")]
    let attrs = {
        use winit::platform::macos::WindowAttributesExtMacOS;
        attrs.with_titlebar_transparent(true).with_title_hidden(true).with_fullsize_content_view(true)
    };
    // windows and linux draw their own window buttons, so the system's title bar goes, and the taskbar gets the app's icon
    #[cfg(not(target_os = "macos"))]
    let attrs = attrs.with_decorations(false).with_window_icon(window_icon());
    // wayland's app id and x11's window class both say mochy, so the desktop matches the window to mochy.desktop
    #[cfg(target_os = "linux")]
    let attrs = {
        use winit::platform::wayland::WindowAttributesExtWayland;
        attrs.with_name("mochy", "mochy")
    };
    #[cfg(target_os = "windows")]
    let attrs = {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs.with_undecorated_shadow(true)
    };
    attrs
}

// switches the window into real os fullscreen (native space on mac, borderless monitor fill on windows and linux)
fn toggle_fullscreen(window: &Window) {
    if window.fullscreen().is_some() {
        window.set_fullscreen(None);
    } else {
        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
    }
}

// macos naps apps whose windows are hidden, which held back the next song, so an activity held while playing keeps it awake
#[cfg(target_os = "macos")]
mod mac_activity {
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

    #[derive(Default)]
    pub struct Awake {
        token: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    }

    impl Awake {
        pub fn set(&mut self, on: bool) {
            match (on, self.token.is_some()) {
                (true, false) => {
                    let info = NSProcessInfo::processInfo();
                    let reason = NSString::from_str("Playing music");
                    self.token = Some(info.beginActivityWithOptions_reason(NSActivityOptions::UserInitiatedAllowingIdleSystemSleep, &reason));
                }
                (false, true) => {
                    if let Some(token) = self.token.take() {
                        unsafe { NSProcessInfo::processInfo().endActivity(&token) };
                    }
                }
                _ => {}
            }
        }
    }
}

// gives the window macos finder's unified toolbar traffic-light inset without showing a separator line
#[cfg(target_os = "macos")]
fn style_macos_window(window: &Window) {
    use objc2_app_kit::{NSView, NSWindowDidExitFullScreenNotification, NSWindowWillEnterFullScreenNotification};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
    let view: &NSView = unsafe { &*(appkit.ns_view.as_ptr() as *const NSView) };
    let Some(ns_window) = view.window() else { return };
    set_finder_toolbar(&ns_window, true);
    // in fullscreen the empty toolbar drops down with the menu bar as a blank gray strip over the rail, so it steps aside there
    unsafe {
        on_fullscreen_change(&ns_window, NSWindowWillEnterFullScreenNotification, false);
        on_fullscreen_change(&ns_window, NSWindowDidExitFullScreenNotification, true);
    }
}

// puts the empty unified toolbar that insets the traffic lights on the window, or takes it off
#[cfg(target_os = "macos")]
fn set_finder_toolbar(ns_window: &objc2_app_kit::NSWindow, on: bool) {
    use objc2::MainThreadOnly;
    use objc2_app_kit::{NSToolbar, NSWindowToolbarStyle};

    if !on {
        ns_window.setToolbar(None);
        return;
    }
    let Some(mtm) = objc2::MainThreadMarker::new() else { return };
    let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), objc2_foundation::ns_string!("mochy-toolbar"));
    ns_window.setToolbar(Some(&toolbar));
    ns_window.setToolbarStyle(NSWindowToolbarStyle::Unified);
}

// turns the toolbar on or off whenever this window posts the given fullscreen notification
#[cfg(target_os = "macos")]
unsafe fn on_fullscreen_change(ns_window: &objc2_app_kit::NSWindow, name: &objc2_foundation::NSNotificationName, toolbar: bool) {
    use objc2_app_kit::NSWindow;
    use objc2_foundation::{NSNotification, NSNotificationCenter};

    let block = block2::RcBlock::new(move |note: std::ptr::NonNull<NSNotification>| {
        let Some(window) = note.as_ref().object().and_then(|o| o.downcast::<NSWindow>().ok()) else { return };
        set_finder_toolbar(&window, toolbar);
    });
    let token = NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(Some(name), Some(ns_window), None, &block);
    // the window lives as long as the app, so the observer is kept for good rather than removed
    std::mem::forget(token);
}

// the app's icon for the taskbar and window switcher on windows and linux
#[cfg(not(target_os = "macos"))]
fn window_icon() -> Option<winit::window::Icon> {
    let decoded = image::load_from_memory(include_bytes!("../assets/app-icons/128x128@2x.png")).ok()?.to_rgba8();
    let (w, h) = decoded.dimensions();
    winit::window::Icon::from_rgba(decoded.into_raw(), w, h).ok()
}

// writes startup gpu info and panics to mochy.log and shows a dialog on windows if the window cannot open
mod diag {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

    fn path() -> &'static PathBuf {
        LOG_PATH.get_or_init(|| {
            let dir = mochy_core::profiles::base_dir();
            let _ = fs::create_dir_all(&dir);
            dir.join("mochy.log")
        })
    }

    pub fn init() {
        let p = path();
        // the last run's log stays beside the new one, since reopening the app is what people do right after something went wrong
        let _ = fs::rename(p, p.with_file_name("mochy.prev.log"));
        let header = format!("mochy {} ({}/{})\n", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
        let _ = fs::write(p, header);
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log(&format!("panic: {info}"));
            prev(info);
        }));
    }

    pub fn log(line: &str) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path()) {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn fatal(msg: &str) {
        eprintln!("{msg}");
        log(&format!("fatal: {msg}"));
        #[cfg(target_os = "windows")]
        show_windows_error(msg);
    }

    #[cfg(target_os = "windows")]
    fn show_windows_error(msg: &str) {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: *mut core::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
        }
        let body = format!("{msg}\n\nLog saved to:\n{}", path().display());
        let wide = |s: &str| OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let text = wide(&body);
        let title = wide("Mochy failed to start");
        unsafe {
            MessageBoxW(core::ptr::null_mut(), text.as_ptr(), title.as_ptr(), 0x0000_0010);
        }
    }
}

// --snapshot out.png saves a frame, --bench n times n, and both take --scale --time --size --scroll --sidebar --pane --tab --pick --open --full --full-at --queue and --pointer x,y
fn headless(args: &[String], gpu_prefs: &gfx::GpuPrefs) -> Result<(), String> {
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let number = |name: &str, default: f32| value(name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let pair = |name: &str| value(name).and_then(|s| s.split_once(['x', ','])).and_then(|(a, b)| Some((a.parse::<f32>().ok()?, b.parse::<f32>().ok()?)));
    let scale = number("--scale", 2.0);
    let time = number("--time", 8.0);
    let (w, h) = pair("--size").unwrap_or((WINDOW_WIDTH, WINDOW_HEIGHT));
    let (pw, ph) = ((w * scale) as u32, (h * scale) as u32);

    let profile = args.iter().any(|a| a == "--profile");
    let t0 = Instant::now();
    let gpu = gfx::Gpu::open_headless(gpu_prefs)?;
    let t_gpu = t0.elapsed();
    let mut text = gfx::TextSystem::new();
    let t_text = t0.elapsed() - t_gpu;
    let mut renderer = gfx::Renderer::new(&gpu, &text);
    let t_ren = t0.elapsed() - t_gpu - t_text;
    let mut shell = shell::Shell::new(&gpu, &mut renderer, Arc::new(|| {}))?;
    let t_shell = t0.elapsed() - t_gpu - t_text - t_ren;
    if profile {
        let info = gpu.adapter.get_info();
        println!("adapter: {} ({:?}, {:?})", info.name, info.device_type, info.backend);
        println!(
            "startup: total={:.1}ms gpu={:.1}ms text={:.1}ms renderer={:.1}ms shell={:.1}ms",
            t0.elapsed().as_secs_f64() * 1000.0,
            t_gpu.as_secs_f64() * 1000.0,
            t_text.as_secs_f64() * 1000.0,
            t_ren.as_secs_f64() * 1000.0,
            t_shell.as_secs_f64() * 1000.0,
        );
    }
    shell.sidebar_open = args.iter().any(|a| a == "--sidebar");
    shell.pane = match value("--pane").map(String::as_str) {
        Some("queue") => Some(shell::PaneTab::Queue),
        Some("lyrics") => Some(shell::PaneTab::Lyrics),
        _ => None,
    };
    shell.tab = match value("--tab").map(String::as_str) {
        Some("library") => shell::Tab::Library,
        Some("search") => shell::Tab::Search,
        _ => shell::Tab::Home,
    };
    let t_ui0 = Instant::now();
    let mut ui = ui::Ui::new();
    if profile {
        println!("ui/icons startup: {:.1}ms", t_ui0.elapsed().as_secs_f64() * 1000.0);
    }
    ui.input.pointer = pair("--pointer");
    let mut scene = gfx::Scene::new();
    // a stand-in for the window's surface, so headless runs go through the same last copy a real window does
    let surface_format = wgpu::TextureFormat::Bgra8Unorm;
    let stand_in = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("stand-in surface"),
        size: wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: surface_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let stand_in = stand_in.create_view(&wgpu::TextureViewDescriptor::default());

    let pick = args.iter().any(|a| a == "--pick");
    let mut draw = |ui: &mut ui::Ui, shell: &mut shell::Shell, t: f32| {
        shell.pump_all(&gpu, &mut renderer);
        scene.begin(w, h, scale);
        ui.begin(t, 1.0 / 60.0);
        shell.frame(ui, &mut scene, &mut text, t);
        ui.end();
        renderer.render(&gpu, &mut scene, &mut text, pw, ph, Some((&stand_in, surface_format, wgpu::SurfaceColorSpace::Srgb)));
        shell.end_frame(&mut renderer);
    };

    // frames keep coming until the feed, the covers it asked for and any lyrics have landed, or twenty seconds pass
    let deadline = Instant::now() + Duration::from_secs(45);
    draw(&mut ui, &mut shell, time - 2.0);
    let mut picked = false;
    // a home with no songs on it plays the first playlist instead, so a picked song is always there to look at
    let mut borrowed = false;
    while shell.waiting() || shell.route_waiting() || (pick && !picked) {
        if pick && !picked && !shell.waiting() && !shell.route_waiting() {
            if borrowed {
                picked = shell.play_route();
                shell.route = None;
                if !picked {
                    eprintln!("nothing on the home page could be played");
                    break;
                }
            } else if shell.pick_first() {
                picked = true;
            } else {
                borrowed = shell.open_first();
                if !borrowed {
                    break;
                }
            }
        }
        if Instant::now() > deadline {
            eprintln!("still waiting on the network after 45 seconds, saving what's there");
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        draw(&mut ui, &mut shell, time - 2.0);
    }
    // an album or playlist page, the full player (pinned partway open with --full-at) and its queue, each waiting for what it asks for
    let flag = |name: &str| args.iter().any(|a| a == name);
    if flag("--open") {
        if shell.open_first() {
            shell.route_progress = Some(1.0);
        } else {
            eprintln!("this time youtube's home has no albums or playlists on it to open");
        }
    }
    if let Some(q) = value("--search") {
        shell.snapshot_search(q);
        let deadline = Instant::now() + Duration::from_secs(20);
        while shell.route_waiting() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            draw(&mut ui, &mut shell, time - 2.0);
        }
        if flag("--open-artist") && !shell.snapshot_open_artist() {
            eprintln!("that search found no artist to open");
        }
        if flag("--play-result") {
            if shell.snapshot_play_result() {
                // the song's stream and lyrics come next, so they're waited for too
                let deadline = Instant::now() + Duration::from_secs(25);
                while (shell.waiting() || !shell.player.has_song()) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                    draw(&mut ui, &mut shell, time - 2.0);
                }
            } else {
                eprintln!("that search found no song to play");
            }
        }
    }
    if flag("--fake-words") {
        shell.fake_word_timing();
    }
    // a moment into the song, so the lyrics have a line being sung
    if let Some(at) = value("--seek").and_then(|v| v.parse::<f64>().ok()) {
        shell.player.seek(at);
        std::thread::sleep(Duration::from_millis(400));
    }
    if flag("--full") {
        shell.full_open = true;
        shell.queue_open = flag("--queue");
        if flag("--menu") {
            shell.open_menu_for_current();
        }
        // pinned fully open unless asked otherwise, since the frames here never move the clock and the slide would never finish
        shell.full_progress = Some(value("--full-at").and_then(|v| v.parse().ok()).unwrap_or(1.0));
    }
    if flag("--settings") {
        shell.open_settings(value("--settings-cat").map(String::as_str), value("--settings-sub").map(String::as_str));
    }
    if flag("--onboarding") {
        shell.open_onboarding(value("--onboarding-step").map(String::as_str), value("--onboarding-modal").map(String::as_str));
    }
    draw(&mut ui, &mut shell, time - 2.0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while (shell.waiting() || shell.route_waiting()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        draw(&mut ui, &mut shell, time - 2.0);
    }
    // the next frames see hovers and scrolls and let their animations finish, a second apart
    if let Some(hero_idx) = value("--hero").and_then(|v| v.parse::<usize>().ok()) {
        // --hero-age leaves the slide that many seconds old, so a bench can run through the middle of it
        shell.set_hero(hero_idx, time - number("--hero-age", 3.0));
        draw(&mut ui, &mut shell, time - 1.5);
    }
    ui.scroll_to(ui::id("home"), number("--scroll", 0.0));
    draw(&mut ui, &mut shell, time - 1.0);
    draw(&mut ui, &mut shell, time);

    if let Some(n) = value("--bench").and_then(|v| v.parse::<u32>().ok()) {
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        text.shape_misses = 0;
        text.layout_hits = 0;
        let (start, mut cpu, mut ui_s, mut ren_s) = (Instant::now(), 0.0, 0.0, 0.0);
        let (mut plan_us, mut encode_us, mut submit_us) = (0u64, 0u64, 0u64);
        for i in 0..n {
            let mut step = || {
                let frame = Instant::now();
                let t = time + i as f32 / 60.0;
                shell.pump(&gpu, &mut renderer);
                scene.begin(w, h, scale);
                ui.begin(t, 1.0 / 60.0);
                shell.frame(&mut ui, &mut scene, &mut text, t);
                ui.end();
                let mid = Instant::now();
                renderer.render(&gpu, &mut scene, &mut text, pw, ph, Some((&stand_in, surface_format, wgpu::SurfaceColorSpace::Srgb)));
                shell.end_frame(&mut renderer);
                let done = Instant::now();
                ui_s += (mid - frame).as_secs_f64();
                ren_s += (done - mid).as_secs_f64();
                cpu += (done - frame).as_secs_f64();
                plan_us += renderer.last_stats.plan_us;
                encode_us += renderer.last_stats.encode_us;
                submit_us += renderer.last_stats.submit_us;
                let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
            };
            #[cfg(target_os = "macos")]
            objc2::rc::autoreleasepool(|_| step());
            #[cfg(not(target_os = "macos"))]
            step();
        }
        let per = |secs: f64| secs * 1000.0 / n.max(1) as f64;
        let (total, cpu) = (per(start.elapsed().as_secs_f64()), per(cpu));
        println!("{n} frames at {pw}x{ph}: {total:.2} ms each, {cpu:.2} ms of it building and submitting, the rest waiting on the gpu");
        if profile {
            let s = renderer.last_stats;
            let nf = n.max(1) as f64;
            println!(
                "profile: ui={:.2}ms ren={:.2}ms (plan={:.2}ms enc={:.2}ms sub={:.2}ms) gpu_wait={:.2}ms | passes={} rpasses={} draws={} quads={} layers={} backdrops={} fills={} pool={} | text: cached={} misses={:.1}/f hits={:.1}/f",
                per(ui_s),
                per(ren_s),
                plan_us as f64 / 1000.0 / nf,
                encode_us as f64 / 1000.0 / nf,
                submit_us as f64 / 1000.0 / nf,
                total - cpu,
                s.passes,
                s.render_passes,
                s.draws,
                s.quads,
                s.layers,
                s.backdrops,
                s.fills,
                s.pool_items,
                text.cached_layouts(),
                text.shape_misses as f64 / nf,
                text.layout_hits as f64 / nf,
            );
        }
    }

    if let Some(path) = value("--snapshot") {
        let (width, height, pixels) = renderer.read_pixels(&gpu).ok_or("The frame couldn't be read back.")?;
        image::save_buffer(path, &pixels, width, height, image::ColorType::Rgba8).map_err(|e| format!("Couldn't save {path} ({e})."))?;
        println!("saved {path} ({width}x{height})");
    }
    Ok(())
}

// plays the first song on the home page with the volume at zero for a few seconds, to check streaming, decoding and the speaker without a sound
fn audio_check(gpu_prefs: &gfx::GpuPrefs) -> Result<(), String> {
    let gpu = gfx::Gpu::open_headless(gpu_prefs)?;
    let text = gfx::TextSystem::new();
    let mut renderer = gfx::Renderer::new(&gpu, &text);
    let mut shell = shell::Shell::new(&gpu, &mut renderer, Arc::new(|| {}))?;
    shell.player.set_volume(0.0);
    let started = Instant::now();
    let mut picked = false;
    let mut reported_load = false;
    loop {
        shell.pump(&gpu, &mut renderer);
        if !picked && shell.feed_ready() {
            if !shell.pick_first() {
                return Err("This time youtube's home has no songs on it, only playlists. Run the check again.".into());
            }
            picked = true;
            println!("picked a song after {:.1}s", started.elapsed().as_secs_f32());
        }
        if let Some(e) = shell.player.error() {
            return Err(format!("playback failed: {e}"));
        }
        if !reported_load && shell.player.has_song() && !shell.player.buffering() {
            println!("first sound after {:.1}s, the song is {:.0}s long", started.elapsed().as_secs_f32(), shell.player.duration());
            reported_load = true;
        }
        if shell.player.position() > 4.0 {
            println!("played to {:.2}s, silently", shell.player.position());
            shell.player.seek(60.0);
            std::thread::sleep(Duration::from_millis(600));
            println!("after seeking to 60s the speaker is at {:.2}s", shell.player.position());
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(40) {
            return Err(format!("nothing played within 40s (picked: {picked}, position {:.2}s)", shell.player.position()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// prefers 8 bit sdr formats before float targets so hyprland never reads srgb ui as linear scrgb
fn pick_surface_format(caps: &wgpu::SurfaceCapabilities) -> Option<wgpu::TextureFormat> {
    const PREFERRED: &[wgpu::TextureFormat] = &[
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        wgpu::TextureFormat::Rgb10a2Unorm,
    ];
    for &fmt in PREFERRED {
        if caps.formats.contains(&fmt) && caps.color_spaces(fmt).contains(wgpu::SurfaceColorSpaces::SRGB) {
            return Some(fmt);
        }
    }
    for &fmt in PREFERRED {
        if caps.formats.contains(&fmt) {
            return Some(fmt);
        }
    }
    caps.formats
        .iter()
        .copied()
        .find(|f| !f.is_srgb() && *f != wgpu::TextureFormat::Rgba16Float)
        .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
        .or_else(|| caps.formats.first().copied())
}

// locks the swapchain to plain srgb when supported so wayland color management never washes dark ui out
fn pick_color_space(caps: &wgpu::SurfaceCapabilities, format: wgpu::TextureFormat) -> wgpu::SurfaceColorSpace {
    if caps.color_spaces(format).contains(wgpu::SurfaceColorSpaces::SRGB) {
        wgpu::SurfaceColorSpace::Srgb
    } else {
        wgpu::SurfaceColorSpace::Auto
    }
}

// prefers opaque compositing so wayland compositors never alpha blend or blur behind the window
fn pick_alpha_mode(caps: &wgpu::SurfaceCapabilities) -> wgpu::CompositeAlphaMode {
    [wgpu::CompositeAlphaMode::Opaque, wgpu::CompositeAlphaMode::Inherit]
        .into_iter()
        .find(|m| caps.alpha_modes.contains(m))
        .or_else(|| caps.alpha_modes.first().copied())
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

#[cfg(test)]
mod surface_tests {
    use super::*;

    #[test]
    fn skips_float_hdr_and_picks_opaque_srgb_on_wayland() {
        let caps = wgpu::SurfaceCapabilities {
            formats: vec![
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Rgba16Float,
                wgpu::TextureFormat::Bgra8Unorm,
            ],
            format_capabilities: vec![
                wgpu::SurfaceFormatCapabilities {
                    format: wgpu::TextureFormat::Bgra8UnormSrgb,
                    color_spaces: wgpu::SurfaceColorSpaces::SRGB,
                },
                wgpu::SurfaceFormatCapabilities {
                    format: wgpu::TextureFormat::Rgba16Float,
                    color_spaces: wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
                },
                wgpu::SurfaceFormatCapabilities {
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    color_spaces: wgpu::SurfaceColorSpaces::SRGB,
                },
            ],
            present_modes: vec![wgpu::PresentMode::Fifo],
            alpha_modes: vec![wgpu::CompositeAlphaMode::PreMultiplied, wgpu::CompositeAlphaMode::Opaque],
            usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
        };
        let format = pick_surface_format(&caps).unwrap();
        assert_eq!(format, wgpu::TextureFormat::Bgra8Unorm);
        assert_eq!(pick_color_space(&caps, format), wgpu::SurfaceColorSpace::Srgb);
        assert_eq!(pick_alpha_mode(&caps), wgpu::CompositeAlphaMode::Opaque);
        assert!(!gfx::present_needs_linear(format, wgpu::SurfaceColorSpace::Srgb));
        assert!(gfx::present_needs_linear(wgpu::TextureFormat::Bgra8UnormSrgb, wgpu::SurfaceColorSpace::Srgb));
        assert!(gfx::present_needs_linear(wgpu::TextureFormat::Rgba16Float, wgpu::SurfaceColorSpace::Auto));
        assert!(gfx::present_needs_linear(wgpu::TextureFormat::Rgba16Float, wgpu::SurfaceColorSpace::ExtendedSrgbLinear));
    }
}

#[cfg(test)]
mod scroll_tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    #[test]
    fn linux_pixel_scroll_scales_and_glides_while_preserving_unscaled_swipe() {
        let delta = MouseScrollDelta::PixelDelta(PhysicalPosition::new(-8.0, -12.0));
        assert_eq!(map_scroll_delta(delta, 2.0, true), (13.2, 19.8, false, Some((4.0, 6.0))));
        assert_eq!(map_scroll_delta(delta, 2.0, false), (4.0, 6.0, true, Some((4.0, 6.0))));
    }

    #[test]
    fn line_scroll_stays_identical_across_platforms() {
        let delta = MouseScrollDelta::LineDelta(0.0, -1.0);
        assert_eq!(map_scroll_delta(delta, 1.5, true), (-0.0, 48.0, false, None));
        assert_eq!(map_scroll_delta(delta, 1.5, false), (-0.0, 48.0, false, None));
    }
}
