use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{
    LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, PlatformError, Window,
    WindowPosition, WindowSize,
    platform::{
        EventLoopProxy, Platform, PointerEventButton, Renderer, WindowAdapter, WindowEvent,
        software_renderer::{
            PremultipliedRgbaColor, RepaintBufferType, SoftwareRenderer, TargetPixel,
        },
    },
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
                DWMWCP_DEFAULT, DWMWCP_ROUND, DwmFlush, DwmSetWindowAttribute,
            },
            Gdi::*,
        },
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::WM_MOUSELEAVE,
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{s, w},
};

use crate::config::GlassMode;

const PROXY_MESSAGE: u32 = WM_APP + 1;
const QUIT_MESSAGE: u32 = WM_APP + 2;
const REPOSITION_MESSAGE: u32 = WM_APP + 3;
/// Posted by the frame clock once per display refresh while a transition runs.
const FRAME_MESSAGE: u32 = WM_APP + 4;
const TIMER: usize = 1;
const VISIBLE_INPUT_TIMER: usize = 2;
const HOVER_TIMER: usize = 4;
/// Pointer polling interval while the flyout is hidden and hover opening is on.
const HOVER_INTERVAL_MS: u32 = 100;
/// Consecutive polls in the zone before opening, so passing pointers don't.
const HOVER_DWELL_TICKS: u8 = 3;
type Task = Box<dyn FnOnce() + Send>;
type EventHandler = Rc<dyn Fn(NativeEvent)>;

/// Duration of the flyout's slide in or out.
const SLIDE_SECONDS: f32 = 0.28;
/// Slide distance in logical pixels when the flyout can't emerge from the
/// monitor's top edge: another monitor lies above, or it is placed at the bottom.
const ENTRANCE_SHORT_SLIDE: f32 = 24.0;

/// Flyout show and hide: the full-size window slides down from `start_top` to
/// its placement while fading in, and an exit plays the same entrance backwards.
/// Only position and opacity change per frame, so DWM recomposes the existing
/// surface; nothing is resized, resampled, or repainted.
#[derive(Clone, Copy)]
struct Slide {
    started: Instant,
    /// Placement in physical pixels: left, top.
    target: (i32, i32),
    start_top: i32,
    /// Plays backwards and hides the window when done.
    exiting: bool,
}

impl Slide {
    /// Fraction of the slide's duration elapsed at `now`, from 0 to 1.
    fn elapsed(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.started).as_secs_f32() / SLIDE_SECONDS).min(1.0)
    }

    /// The same slide heading the other way from where it is at `now`, so a
    /// reopen during an exit (or a close during an entrance) doesn't jump.
    fn reversed(self, now: Instant) -> Self {
        let remaining = 1.0 - self.elapsed(now);
        Self {
            started: now
                .checked_sub(Duration::from_secs_f32(remaining * SLIDE_SECONDS))
                .unwrap_or(now),
            exiting: !self.exiting,
            ..self
        }
    }

    /// Top edge and opacity at `now`.
    fn frame(&self, now: Instant) -> (i32, u8) {
        let elapsed = self.elapsed(now);
        let progress = if self.exiting { 1.0 - elapsed } else { elapsed };
        entrance_frame(self.start_top, self.target.1, progress)
    }
}

/// Top edge where the entrance starts. The flyout emerges from the monitor's
/// top edge (fully above it at the start) unless `emerge` is false, when it
/// slides `short_slide` pixels but never starts above the monitor.
fn entrance_start(
    target_top: i32,
    height: i32,
    monitor_top: i32,
    emerge: bool,
    short_slide: i32,
) -> i32 {
    if emerge {
        monitor_top - height
    } else {
        (target_top - short_slide).max(monitor_top).min(target_top)
    }
}

/// Top edge and opacity for an entrance at `progress` from 0 to 1.
fn entrance_frame(start_top: i32, target_top: i32, progress: f32) -> (i32, u8) {
    let progress = progress.clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - progress).powi(3);
    let top = start_top as f32 + (target_top - start_top) as f32 * eased;
    let opacity = (255.0 * (progress / 0.4).min(1.0)).round() as u8;
    (top.round() as i32, opacity)
}

/// Transition frames paced by the display. A helper thread waits in `DwmFlush`,
/// which returns after each desktop composition, and posts `FRAME_MESSAGE`.
/// `WM_TIMER` makes a poor frame clock: it is low priority, rounded to the
/// system timer resolution (often 15.6 ms), and drifts against the refresh.
struct FrameClock {
    running: AtomicBool,
    /// A frame message is queued but not yet handled. At most one is in flight,
    /// so a busy UI thread skips frames instead of falling behind.
    pending: AtomicBool,
}

impl FrameClock {
    fn run(&self, hwnd: isize) {
        let hwnd = HWND(hwnd as *mut _);
        while self.running.load(Ordering::Acquire) {
            let waited = Instant::now();
            // SAFETY: DwmFlush takes no arguments and only blocks this thread.
            let flushed = unsafe { DwmFlush() }.is_ok();
            // Without composition (display off, some remote sessions) DwmFlush can
            // fail or return at once. Never spin; approximate 60 Hz instead.
            if !flushed {
                std::thread::sleep(Duration::from_millis(16));
            } else if waited.elapsed() < Duration::from_millis(1) {
                std::thread::sleep(Duration::from_millis(2));
            }
            if !self.running.load(Ordering::Acquire) {
                break;
            }
            if self.pending.swap(true, Ordering::AcqRel) {
                continue;
            }
            // SAFETY: Posts an integer-only message. The owner stops the clock before
            // destroying the window, and posting to a destroyed HWND fails safely.
            if unsafe { PostMessageW(Some(hwnd), FRAME_MESSAGE, WPARAM(0), LPARAM(0)) }.is_err() {
                break;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Fade {
    started: Instant,
    from: u8,
    to: u8,
    seconds: f32,
}

/// Alpha fade of the flyout when it cannot slide.
const FADE_SECONDS: f32 = 0.12;
/// The lyrics overlay fades more slowly, so lines drift in and out of view.
const OVERLAY_FADE_SECONDS: f32 = 0.3;

/// What a native window is for. The flyout is created first; secondary
/// windows are passive: they never take focus and let clicks through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRole {
    Flyout,
    Notification,
    Overlay,
}

/// `ACCENT_DISABLED` and `ACCENT_ENABLE_ACRYLICBLURBEHIND` from the
/// undocumented `ACCENT_STATE` enum used by `SetWindowCompositionAttribute`.
const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
/// `WCA_ACCENT_POLICY` from the undocumented `WINDOWCOMPOSITIONATTRIB` enum.
const WCA_ACCENT_POLICY: u32 = 19;

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    /// Tint colour as `0xAABBGGRR`.
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct CompositionAttributeData {
    attribute: u32,
    data: *mut std::ffi::c_void,
    size: usize,
}

type SetWindowCompositionAttribute =
    unsafe extern "system" fn(HWND, *mut CompositionAttributeData) -> windows::core::BOOL;

/// `DWMWA_COLOR_DEFAULT` for `DWMWA_BORDER_COLOR`: the system border colour.
const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
/// `DWMWA_COLOR_NONE` for `DWMWA_BORDER_COLOR`: no border at all.
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

/// Set the Windows 11 corner style and border colour (`0x00BBGGRR`). Earlier
/// Windows versions reject both attributes, leaving square acrylic corners.
fn set_dwm_corners(hwnd: HWND, corners: DWM_WINDOW_CORNER_PREFERENCE, border: u32) {
    // SAFETY: Both attribute values are live 4-byte values for the duration of
    // each call, matching the sizes DWM expects for these attributes.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corners as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Pack an RGB tint and its opacity into the accent policy's `0xAABBGGRR` colour.
fn accent_color([red, green, blue]: [u8; 3], alpha: u8) -> u32 {
    u32::from_le_bytes([red, green, blue, alpha])
}

/// Ask DWM to draw (or stop drawing) live acrylic behind the window.
///
/// This uses the undocumented but long-stable `SetWindowCompositionAttribute`
/// accent policy. The documented `DWMWA_SYSTEMBACKDROP_TYPE` acrylic falls back
/// to a flat colour for windows that never activate, which the flyout never does.
fn set_accent(hwnd: HWND, state: u32, gradient_color: u32) -> bool {
    // SAFETY: user32 is always loaded in a GUI process. The looked-up symbol has
    // had this signature since Windows 7, and the attribute data points to a
    // live, correctly sized AccentPolicy for the duration of the call.
    unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
            return false;
        };
        let Some(function) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) else {
            return false;
        };
        let function: SetWindowCompositionAttribute = std::mem::transmute(function);
        let mut policy = AccentPolicy {
            state,
            flags: 0,
            gradient_color,
            animation_id: 0,
        };
        let mut data = CompositionAttributeData {
            attribute: WCA_ACCENT_POLICY,
            data: (&mut policy as *mut AccentPolicy).cast(),
            size: std::mem::size_of::<AccentPolicy>(),
        };
        function(hwnd, &mut data).as_bool()
    }
}

#[derive(Clone, Copy)]
pub enum NativeEvent {
    ManualLaunch,
    Toggle,
    Shortcut,
    Escape,
    Show,
    OutsideClick,
    Exit,
    TrayMenu,
    TrayCreated,
    Interaction,
    CancelInteraction,
    Resume,
    SettingsChanged,
    Reload,
    Hover,
}

#[derive(Default)]
struct Shared {
    hwnd: AtomicIsize,
    queue: Mutex<VecDeque<Task>>,
}

impl Shared {
    fn post(&self, message: u32) -> Result<(), slint::EventLoopError> {
        let hwnd = HWND(self.hwnd.load(Ordering::Acquire) as *mut _);
        if hwnd.is_invalid() {
            return Err(slint::EventLoopError::EventLoopTerminated);
        }
        // SAFETY: The handle is published only while the UI window exists. A concurrent
        // shutdown makes PostMessage fail safely; no pointers are transferred in messages.
        unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }

    fn drain(&self) {
        loop {
            let task = self
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            match task {
                Some(task) => task(),
                None => break,
            }
        }
    }
}

struct Proxy(Arc<Shared>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        self.0.post(QUIT_MESSAGE)
    }
    fn invoke_from_event_loop(&self, event: Task) -> Result<(), slint::EventLoopError> {
        self.0
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(event);
        self.0.post(PROXY_MESSAGE)
    }
}

pub struct BackendState {
    window: RefCell<Option<Rc<NativeWindow>>>,
    notification: RefCell<Weak<NativeWindow>>,
    overlay: RefCell<Weak<NativeWindow>>,
    /// Role of the next secondary window Slint asks for.
    next_role: Cell<WindowRole>,
    shared: Arc<Shared>,
}

impl BackendState {
    pub fn window(&self) -> Option<Rc<NativeWindow>> {
        self.window.borrow().clone()
    }

    pub(crate) fn notification(&self) -> Option<Rc<NativeWindow>> {
        self.notification.borrow().upgrade()
    }

    pub(crate) fn overlay(&self) -> Option<Rc<NativeWindow>> {
        self.overlay.borrow().upgrade()
    }

    /// Run `create` with secondary windows taking `role`. Slint creates a
    /// component's window on first use, so `create` must touch `window()`.
    pub(crate) fn with_role<T>(&self, role: WindowRole, create: impl FnOnce() -> T) -> T {
        let previous = self.next_role.replace(role);
        let result = create();
        self.next_role.set(previous);
        result
    }

    fn slot(&self, role: WindowRole) -> Option<&RefCell<Weak<NativeWindow>>> {
        match role {
            WindowRole::Flyout => None,
            WindowRole::Notification => Some(&self.notification),
            WindowRole::Overlay => Some(&self.overlay),
        }
    }
}

struct Backend(Rc<BackendState>);

impl Platform for Backend {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let role = if self.0.window.borrow().is_some() {
            self.0.next_role.get()
        } else {
            WindowRole::Flyout
        };
        let slot = self.0.slot(role);
        if role == WindowRole::Flyout && self.0.window.borrow().is_some()
            || slot.is_some_and(|slot| slot.borrow().upgrade().is_some())
        {
            return Err(format!("The {role:?} window already exists").into());
        }
        let window = NativeWindow::new(self.0.shared.clone(), role)
            .map_err(|e| PlatformError::Other(e.to_string()))?;
        match slot {
            Some(slot) => *slot.borrow_mut() = Rc::downgrade(&window),
            None => *self.0.window.borrow_mut() = Some(window.clone()),
        }
        Ok(window)
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.0.shared.clone())))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let window = self
            .0
            .window
            .borrow()
            .clone()
            .ok_or_else(|| PlatformError::Other("No flyout window".into()))?;
        loop {
            slint::platform::update_timers_and_animations();
            let delay = slint::platform::duration_until_next_timer_update();
            let mut animating = false;
            for open in [
                Some(window.clone()),
                self.0.notification(),
                self.0.overlay(),
            ]
            .into_iter()
            .flatten()
            .filter(|w| w.visible.get() && w.window.has_active_animations())
            {
                open.request_redraw();
                animating = true;
            }
            let delay = if animating {
                Some(
                    delay
                        .unwrap_or(Duration::from_millis(16))
                        .min(Duration::from_millis(16)),
                )
            } else {
                delay
            };
            // SAFETY: The message pump and its timer belong to the current UI thread.
            unsafe {
                let _ = KillTimer(Some(window.hwnd.get()), TIMER);
                if let Some(delay) = delay {
                    SetTimer(
                        Some(window.hwnd.get()),
                        TIMER,
                        delay.as_millis().clamp(1, u128::from(u32::MAX)) as u32,
                        None,
                    );
                }
                let mut message = MSG::default();
                let result = GetMessageW(&mut message, None, 0, 0).0;
                if result == -1 {
                    return Err(PlatformError::Other(
                        windows::core::Error::from_thread().to_string(),
                    ));
                }
                if result == 0 {
                    break;
                }
                // Refresh Slint's cached monotonic clock after an arbitrarily long
                // blocking wait, before callbacks create timers from this message.
                slint::platform::update_timers_and_animations();
                if super::welcome::handle_message(&message)
                    || super::settings_dialog::handle_message(&message)
                    || super::history_dialog::handle_message(&message)
                {
                    continue;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }
}

pub fn initialize() -> Result<Rc<BackendState>, Box<dyn std::error::Error>> {
    // SAFETY: Called before creating any HWND on the main thread. Failure is benign
    // if a manifest or host has already selected per-monitor awareness.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let state = Rc::new(BackendState {
        window: RefCell::new(None),
        notification: RefCell::default(),
        overlay: RefCell::default(),
        next_role: Cell::new(WindowRole::Notification),
        shared: Arc::new(Shared::default()),
    });
    slint::platform::set_platform(Box::new(Backend(state.clone())))?;
    Ok(state)
}

/// Native 32-bit premultiplied BGRA pixels let GDI display Slint's retained
/// buffer without a copy. DWM ignores the alpha byte unless acrylic is on, in
/// which case transparent pixels reveal the live backdrop.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
struct Bgra(u32);

impl TargetPixel for Bgra {
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self(u32::from_le_bytes([blue, green, red, 255]))
    }
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let [blue, green, red, alpha] = self.0.to_le_bytes();
        let inverse = 255 - u32::from(color.alpha);
        let blend = |old: u8, new: u8| {
            (u32::from(new) + (u32::from(old) * inverse + 127) / 255).min(255) as u8
        };
        self.0 = u32::from_le_bytes([
            blend(blue, color.blue),
            blend(green, color.green),
            blend(red, color.red),
            blend(alpha, color.alpha),
        ]);
    }
    /// Dirty regions start transparent so partial repaints over a transparent
    /// window background do not accumulate old frames.
    fn background() -> Self {
        Self(0)
    }
}

pub struct NativeWindow {
    role: WindowRole,
    window: Window,
    renderer: SoftwareRenderer,
    hwnd: Cell<HWND>,
    size: Cell<PhysicalSize>,
    visible: Cell<bool>,
    dirty: Cell<bool>,
    tracking_mouse: Cell<bool>,
    pixels: RefCell<Vec<Bgra>>,
    /// Pixel size and scale of the last render, to detect when reused pixels are stale.
    rendered: Cell<(PhysicalSize, f32)>,
    shared: Arc<Shared>,
    event_handler: RefCell<Option<EventHandler>>,
    mouse_was_down: Cell<bool>,
    escape_was_down: Cell<bool>,
    previous_foreground: Cell<HWND>,
    pointer_down: Cell<bool>,
    taskbar_created: Cell<u32>,
    placement: Cell<(crate::config::Position, crate::config::Monitor, u16)>,
    outside_click: Cell<bool>,
    animation_enabled: Cell<bool>,
    opacity: Cell<u8>,
    hover_enabled: Cell<bool>,
    hover_ticks: Cell<u8>,
    hover_latched: Cell<bool>,
    hover_monitor: Cell<Option<HMONITOR>>,
    slide: Cell<Option<Slide>>,
    fade: Cell<Option<Fade>>,
    /// Runs only while a fade or slide is in progress.
    frame_clock: RefCell<Option<Arc<FrameClock>>>,
    glass_active: Cell<bool>,
    glass_warned: Cell<bool>,
}

impl NativeWindow {
    fn new(shared: Arc<Shared>, role: WindowRole) -> windows::core::Result<Rc<Self>> {
        let initial = match role {
            WindowRole::Flyout => PhysicalSize::new(452, 196),
            WindowRole::Notification => PhysicalSize::new(328, 78),
            WindowRole::Overlay => PhysicalSize::new(580, 84),
        };
        let native = Rc::new_cyclic(|weak| Self {
            role,
            window: Window::new(weak.clone()),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(
                RepaintBufferType::ReusedBuffer,
            ),
            hwnd: Cell::new(HWND::default()),
            size: Cell::new(initial),
            visible: Cell::new(false),
            dirty: Cell::new(true),
            tracking_mouse: Cell::new(false),
            pixels: RefCell::new(Vec::new()),
            rendered: Cell::new((PhysicalSize::default(), 0.0)),
            shared,
            event_handler: RefCell::new(None),
            mouse_was_down: Cell::new(false),
            escape_was_down: Cell::new(false),
            previous_foreground: Cell::default(),
            pointer_down: Cell::new(false),
            taskbar_created: Cell::new(0),
            placement: Cell::new((
                crate::config::Position::TopCenter,
                crate::config::Monitor::Active,
                20,
            )),
            outside_click: Cell::new(true),
            animation_enabled: Cell::new(true),
            opacity: Cell::new(255),
            hover_enabled: Cell::new(false),
            hover_ticks: Cell::new(0),
            hover_latched: Cell::new(true),
            hover_monitor: Cell::new(None),
            slide: Cell::new(None),
            fade: Cell::new(None),
            frame_clock: RefCell::new(None),
            glass_active: Cell::new(false),
            glass_warned: Cell::new(false),
        });
        // SAFETY: The registered procedure is valid for the process lifetime. The
        // stable Rc allocation outlives the HWND, and only its UI thread accesses it.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let (class_name, title) = match role {
                WindowRole::Flyout => (w!("MediaFlyoutWindow"), w!("Media Flyout")),
                WindowRole::Notification => (w!("MediaFlyoutNotification"), w!("Now playing")),
                WindowRole::Overlay => (w!("MediaFlyoutLyrics"), w!("Lyrics")),
            };
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                let error = windows::core::Error::from_thread();
                if error.code()
                    != windows::core::HRESULT::from_win32(
                        windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.0,
                    )
                {
                    return Err(error);
                }
            }
            let mut extended_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
            if role != WindowRole::Flyout {
                extended_style |= WS_EX_TRANSPARENT;
            }
            let hwnd = CreateWindowExW(
                extended_style,
                class_name,
                title,
                WS_POPUP,
                0,
                0,
                initial.width as i32,
                initial.height as i32,
                None,
                None,
                Some(instance.into()),
                Some(Rc::as_ptr(&native).cast()),
            )?;
            native.hwnd.set(hwnd);
            SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            )?;
            if role == WindowRole::Flyout {
                native
                    .taskbar_created
                    .set(RegisterWindowMessageW(w!("TaskbarCreated")));
                native.shared.hwnd.store(hwnd.0 as isize, Ordering::Release);
            }
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            native.dispatch(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            native.resize(
                LogicalSize::new(initial.width as f32, initial.height as f32).to_physical(scale),
            );
        }
        Ok(native)
    }

    pub fn handle(&self) -> HWND {
        self.hwnd.get()
    }

    pub fn focus_for_shortcut(&self) -> bool {
        let hwnd = self.handle();
        // SAFETY: Only the shortcut path explicitly activates our UI-thread window.
        unsafe {
            let previous = GetForegroundWindow();
            if !SetForegroundWindow(hwnd).as_bool() {
                return false;
            }
            let _ = SetFocus(Some(hwnd));
            self.previous_foreground.set(previous);
            GetFocus() == hwnd
        }
    }

    pub fn restore_focus(&self) {
        let previous = self.previous_foreground.take();
        // SAFETY: Only return activation if the user hasn't already switched away.
        unsafe {
            if GetForegroundWindow() == self.handle() && IsWindow(Some(previous)).as_bool() {
                let _ = SetForegroundWindow(previous);
            }
        }
    }

    pub fn set_event_handler(&self, handler: impl Fn(NativeEvent) + 'static) {
        *self.event_handler.borrow_mut() = Some(Rc::new(handler));
    }

    pub fn configure(&self, settings: &crate::config::Settings) {
        let flyout = self.role == WindowRole::Flyout;
        if flyout {
            self.placement
                .set((settings.position, settings.monitor, settings.margin));
            self.outside_click.set(settings.dismiss_on_outside_click);
            self.hover_enabled.set(settings.open_on_hover);
            self.sync_hover_timer();
        }
        let mut animation = windows::core::BOOL::from(true);
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one initialized BOOL. This
        // respects Windows' animation preference in addition to the app setting.
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut animation as *mut windows::core::BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
        self.animation_enabled
            .set(settings.animations && animation.as_bool());
        if !self.animation_enabled.get() {
            self.finish_transition();
        }
        if flyout && self.visible.get() {
            self.position_at_top();
        }
        if !settings.glass.is_on() || high_contrast() {
            self.clear_glass();
        }
    }

    /// Turn live acrylic on behind the window, tinted with `tint` at `alpha`.
    ///
    /// Returns false when the flat surface must be used instead: in high-contrast
    /// mode, when Windows transparency effects are off, or when the composition
    /// call is unavailable.
    ///
    /// DWM draws the blur under the whole window rectangle and ignores the
    /// window region, so acrylic replaces the region with Windows 11's own
    /// rounded corners, with DWM's border turned off so the edge is pure acrylic.
    pub fn set_glass(&self, mode: GlassMode, tint: [u8; 3], alpha: u8) -> bool {
        if !mode.is_on() || high_contrast() || !super::settings::transparency_effects_enabled() {
            self.clear_glass();
            return false;
        }
        if !set_accent(
            self.hwnd.get(),
            ACCENT_ENABLE_ACRYLICBLURBEHIND,
            accent_color(tint, alpha),
        ) {
            if !self.glass_warned.replace(true) {
                eprintln!("Media Flyout: acrylic background unavailable");
            }
            self.clear_glass();
            return false;
        }
        self.glass_active.set(true);
        set_dwm_corners(self.hwnd.get(), DWMWCP_ROUND, DWMWA_COLOR_NONE);
        // SAFETY: Removing the region of our own window; Windows owns no region afterwards.
        unsafe {
            SetWindowRgn(self.hwnd.get(), None, true);
        }
        self.request_redraw();
        true
    }

    pub fn clear_glass(&self) {
        if self.glass_active.replace(false) {
            set_accent(self.hwnd.get(), ACCENT_DISABLED, 0);
            set_dwm_corners(self.hwnd.get(), DWMWCP_DEFAULT, DWMWA_COLOR_DEFAULT);
            self.round_corners();
            self.request_redraw();
        }
    }

    /// Whether transitions run: the app's setting and Windows' client-area animations.
    pub fn animations_enabled(&self) -> bool {
        self.animation_enabled.get()
    }

    /// Force transitions on or off regardless of Windows' animation setting,
    /// which is often off on build servers.
    #[cfg(test)]
    pub(crate) fn force_animations(&self, enabled: bool) {
        self.animation_enabled.set(enabled);
        if !enabled {
            self.finish_transition();
        }
    }

    pub fn glass_active(&self) -> bool {
        self.glass_active.get()
    }

    pub fn finish_transition(&self) {
        self.end_slide();
        self.fade.set(None);
        self.stop_frame_clock();
        // SAFETY: The layered window belongs to this UI thread.
        unsafe {
            if !self.visible.get() {
                let _ = ShowWindow(self.hwnd.get(), SW_HIDE);
            }
            self.opacity.set(255);
            let _ = SetLayeredWindowAttributes(
                self.hwnd.get(),
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            );
        }
    }

    /// Paint the first frame now, then time the transition from here, so the
    /// first animated frame doesn't skip the time spent rendering it.
    fn start_transition_clock(&self) {
        // SAFETY: Synchronous WM_PAINT for our own window on its owning thread.
        unsafe {
            let _ = UpdateWindow(self.hwnd.get());
        }
        let now = Instant::now();
        if let Some(slide) = self.slide.get() {
            self.slide.set(Some(Slide {
                started: now,
                ..slide
            }));
        }
        if let Some(fade) = self.fade.get() {
            self.fade.set(Some(Fade {
                started: now,
                ..fade
            }));
        }
        self.start_frame_clock();
    }

    fn start_frame_clock(&self) {
        if self.frame_clock.borrow().is_some() {
            return;
        }
        let clock = Arc::new(FrameClock {
            running: AtomicBool::new(true),
            pending: AtomicBool::new(false),
        });
        let hwnd = self.hwnd.get().0 as isize;
        let thread_clock = clock.clone();
        let spawned = std::thread::Builder::new()
            .name("frame clock".into())
            .spawn(move || thread_clock.run(hwnd));
        if spawned.is_ok() {
            *self.frame_clock.borrow_mut() = Some(clock);
        } else {
            // Nothing would advance the transition; jump to its end state instead.
            self.finish_transition();
        }
    }

    /// The clock thread notices within one frame and exits on its own.
    fn stop_frame_clock(&self) {
        if let Some(clock) = self.frame_clock.borrow_mut().take() {
            clock.running.store(false, Ordering::Release);
        }
    }

    fn handle_frame(&self) {
        let clock = self.frame_clock.borrow().clone();
        if let Some(clock) = clock {
            clock.pending.store(false, Ordering::Release);
        }
        self.advance_fade();
    }

    /// Set up a slide from the window's current, final placement and move the
    /// window to its first frame: off screen and transparent for an entrance,
    /// in place for an exit. Returns false if it cannot run, so the caller
    /// falls back to a fade.
    fn begin_slide(&self, exiting: bool) -> bool {
        let monitor = self.monitor();
        let mut rect = RECT::default();
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Initialized output buffers for our live HWND and a live monitor.
        unsafe {
            if GetWindowRect(self.hwnd.get(), &mut rect).is_err()
                || !GetMonitorInfoW(monitor, &mut info).as_bool()
            {
                return false;
            }
        }
        let height = rect.bottom - rect.top;
        let monitor_top = info.rcMonitor.top;
        // Starting above the edge would show the flyout on a monitor stacked above.
        let above = RECT {
            left: rect.left,
            top: monitor_top - height,
            right: rect.right,
            bottom: monitor_top,
        };
        // SAFETY: Reads only the initialized RECT above.
        let monitor_above = unsafe { !MonitorFromRect(&above, MONITOR_DEFAULTTONULL).is_invalid() };
        let at_top = matches!(
            self.placement.get().0,
            crate::config::Position::TopCenter
                | crate::config::Position::TopLeft
                | crate::config::Position::TopRight
        );
        let start_top = entrance_start(
            rect.top,
            height,
            monitor_top,
            at_top && !monitor_above,
            (ENTRANCE_SHORT_SLIDE * self.window.scale_factor()).round() as i32,
        );
        self.fade.set(None);
        let now = Instant::now();
        let slide = Slide {
            started: now,
            target: (rect.left, rect.top),
            start_top,
            exiting,
        };
        self.slide.set(Some(slide));
        let (top, opacity) = slide.frame(now);
        self.apply_frame((rect.left, top), opacity);
        true
    }

    fn advance_slide(&self) {
        let Some(slide) = self.slide.get() else {
            return;
        };
        let now = Instant::now();
        if slide.elapsed(now) >= 1.0 {
            self.end_slide();
            self.stop_frame_clock();
            return;
        }
        let (top, opacity) = slide.frame(now);
        self.apply_frame((slide.target.0, top), opacity);
    }

    /// Jump to the end of a running slide: in place at full opacity, or hidden
    /// for an exit. The hidden window is left in place at full opacity.
    fn end_slide(&self) {
        if let Some(slide) = self.slide.take() {
            if slide.exiting {
                // SAFETY: Hides our own window on its owning thread.
                unsafe {
                    let _ = ShowWindow(self.hwnd.get(), SW_HIDE);
                }
            }
            self.apply_frame(slide.target, 255);
        }
    }

    /// Move the window and set its opacity. Moving a top-level window only makes
    /// DWM recompose its existing surface, so no frame is rendered or painted.
    fn apply_frame(&self, (left, top): (i32, i32), opacity: u8) {
        // SAFETY: Our own layered window, changed on its owning thread without activation.
        unsafe {
            if self.opacity.replace(opacity) != opacity {
                let _ = SetLayeredWindowAttributes(
                    self.hwnd.get(),
                    windows::Win32::Foundation::COLORREF(0),
                    opacity,
                    LWA_ALPHA,
                );
            }
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                left,
                top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn advance_fade(&self) {
        if self.slide.get().is_some() {
            self.advance_slide();
            return;
        }
        let Some(fade) = self.fade.get() else {
            // Ended elsewhere, e.g. by a DPI change mid-slide; don't keep ticking.
            self.stop_frame_clock();
            return;
        };
        let progress = (fade.started.elapsed().as_secs_f32() / fade.seconds).min(1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        let opacity = (f32::from(fade.from) + (f32::from(fade.to) - f32::from(fade.from)) * eased)
            .round() as u8;
        self.opacity.set(opacity);
        // SAFETY: Alpha changes reuse the already rendered window surface.
        unsafe {
            let _ = SetLayeredWindowAttributes(
                self.hwnd.get(),
                windows::Win32::Foundation::COLORREF(0),
                opacity,
                LWA_ALPHA,
            );
        }
        if progress >= 1.0 {
            self.finish_transition();
        }
    }

    /// Show or hide a passive window with a slow alpha fade, never
    /// activating it. Changing direction mid-fade turns around in place.
    fn fade_passive(&self, visible: bool, was_visible: bool) -> Result<(), PlatformError> {
        if visible {
            self.request_redraw();
        }
        if was_visible == visible {
            // Any running fade already heads this way.
            return Ok(());
        }
        let animate = self.animation_enabled.get();
        if animate {
            let from = if self.fade.get().is_some() {
                self.opacity.get()
            } else if visible {
                0
            } else {
                255
            };
            self.fade.set(Some(Fade {
                started: Instant::now(),
                from,
                to: if visible { 255 } else { 0 },
                seconds: OVERLAY_FADE_SECONDS,
            }));
            self.opacity.set(from);
            // SAFETY: Alpha of our own layered window, set on its owning thread
            // before it is shown so the first frame is not fully opaque.
            unsafe {
                let _ = SetLayeredWindowAttributes(
                    self.hwnd.get(),
                    windows::Win32::Foundation::COLORREF(0),
                    from,
                    LWA_ALPHA,
                );
            }
        }
        if visible {
            // SAFETY: Shows our own window on its owning thread without
            // activating it or applying the launcher's show command.
            let shown = unsafe {
                SetWindowPos(
                    self.hwnd.get(),
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                )
            };
            if let Err(error) = shown {
                self.visible.set(was_visible);
                self.finish_transition();
                return Err(PlatformError::Other(error.to_string()));
            }
        }
        if animate {
            self.start_transition_clock();
        } else {
            // Hides the window when it is no longer visible.
            self.finish_transition();
        }
        Ok(())
    }

    fn emit(&self, event: NativeEvent) {
        let handler = self.event_handler.borrow().clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    fn check_visible_input(&self) {
        if !self.visible.get() {
            return;
        }
        // SAFETY: These read-only input queries require no pointers other than our
        // initialized POINT/RECT. They run only while the flyout is visible.
        unsafe {
            let escape = GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0;
            if escape && !self.escape_was_down.replace(escape) && GetFocus() != self.handle() {
                self.emit(NativeEvent::Escape);
                return;
            }
            self.escape_was_down.set(escape);
            let down = GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0;
            if down && !self.mouse_was_down.replace(down) && self.outside_click.get() {
                let mut point = windows::Win32::Foundation::POINT::default();
                let mut rect = RECT::default();
                if GetCursorPos(&mut point).is_ok()
                    && GetWindowRect(self.hwnd.get(), &mut rect).is_ok()
                    && (point.x < rect.left
                        || point.x >= rect.right
                        || point.y < rect.top
                        || point.y >= rect.bottom)
                {
                    self.emit(NativeEvent::OutsideClick);
                }
            } else {
                self.mouse_was_down.set(down);
            }
        }
    }

    pub fn position_at_top(&self) {
        let (position, monitor, margin) = self.placement.get();
        let monitor = self
            .hover_monitor
            .get()
            .unwrap_or_else(|| super::monitor::target(monitor));
        self.place_on_monitor(monitor, position, margin);
    }

    /// Poll the pointer only while hidden with hover opening enabled.
    fn sync_hover_timer(&self) {
        // SAFETY: The timer belongs to our HWND on its owning UI thread.
        unsafe {
            if self.hover_enabled.get() && !self.visible.get() {
                self.hover_ticks.set(0);
                // Require the pointer to leave the zone first, so dismissing the
                // flyout while the pointer rests there does not reopen it.
                self.hover_latched.set(true);
                SetTimer(Some(self.hwnd.get()), HOVER_TIMER, HOVER_INTERVAL_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd.get()), HOVER_TIMER);
            }
        }
    }

    fn check_hover(&self) {
        if !self.hover_enabled.get() || self.visible.get() {
            return;
        }
        // SAFETY: Read-only pointer, button, and monitor queries into local buffers.
        unsafe {
            let mut point = windows::Win32::Foundation::POINT::default();
            if GetCursorPos(&mut point).is_err() {
                return;
            }
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return;
            }
            let bounds = info.rcMonitor;
            let in_zone = super::geometry::in_hover_zone(
                (bounds.left, bounds.top, bounds.right, bounds.bottom),
                (point.x, point.y),
                self.size.get().width as i32 / 2,
            );
            if !in_zone {
                self.hover_latched.set(false);
                self.hover_ticks.set(0);
                return;
            }
            // Dragging a window to the top opens Snap Layouts; never compete with it.
            let button_down = GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0;
            if self.hover_latched.get() || button_down {
                self.hover_ticks.set(0);
                return;
            }
            let ticks = self.hover_ticks.get().saturating_add(1);
            self.hover_ticks.set(ticks);
            if ticks < HOVER_DWELL_TICKS || super::monitor::foreground_fullscreen(monitor) {
                return;
            }
            self.hover_latched.set(true);
            self.hover_ticks.set(0);
            self.hover_monitor.set(Some(monitor));
            self.emit(NativeEvent::Hover);
            if !self.visible.get() {
                self.hover_monitor.set(None);
            }
        }
    }

    pub(crate) fn position_notification(
        &self,
        monitor: HMONITOR,
        settings: &crate::config::Settings,
    ) {
        self.place_passive(monitor, settings.notification_position, settings.margin);
    }

    /// Place a secondary window on `monitor`. Moving to a monitor with a
    /// different scale resizes the window, so place it again at its new size.
    pub(crate) fn place_passive(
        &self,
        monitor: HMONITOR,
        position: crate::config::Position,
        margin: u16,
    ) {
        let old_size = self.size.get();
        self.place_on_monitor(monitor, position, margin);
        if self.size.get() != old_size {
            self.place_on_monitor(monitor, position, margin);
        }
    }

    pub(crate) fn monitor(&self) -> HMONITOR {
        // SAFETY: Queries the monitor associated with our live HWND.
        unsafe { MonitorFromWindow(self.hwnd.get(), MONITOR_DEFAULTTOPRIMARY) }
    }

    fn place_on_monitor(&self, monitor: HMONITOR, position: crate::config::Position, margin: u16) {
        // SAFETY: Both the monitor info buffer and the HWND are valid for these calls.
        unsafe {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let size = self.size.get();
                let (left, top) = super::geometry::place(
                    (
                        info.rcWork.left,
                        info.rcWork.top,
                        info.rcWork.right,
                        info.rcWork.bottom,
                    ),
                    (size.width as i32, size.height as i32),
                    (f32::from(margin) * self.window.scale_factor()) as i32,
                    position,
                );
                // A running slide owns the position; retarget it, and its next
                // frame moves there, instead of jumping mid-animation.
                let mut moving = SWP_NOSIZE | SWP_NOACTIVATE;
                if let Some(slide) = self.slide.get() {
                    self.slide.set(Some(Slide {
                        target: (left, top),
                        start_top: slide.start_top + (top - slide.target.1),
                        ..slide
                    }));
                    moving |= SWP_NOMOVE;
                }
                let _ = SetWindowPos(self.hwnd.get(), Some(HWND_TOPMOST), left, top, 0, 0, moving);
            }
        }
    }

    fn dispatch(&self, event: WindowEvent) {
        let _ = self.window.dispatch_event_with_result(event);
    }

    fn resize(&self, size: PhysicalSize) {
        let size = PhysicalSize::new(size.width.clamp(1, 4096), size.height.clamp(1, 4096));
        // SAFETY: The HWND belongs to this thread. No activation is requested.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                0,
                0,
                size.width as i32,
                size.height as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.size.set(size);
        let scale = self.window.scale_factor();
        self.dispatch(WindowEvent::Resized {
            size: LogicalSize::new(size.width as f32 / scale, size.height as f32 / scale),
        });
        self.round_corners();
        self.request_redraw();
    }

    fn round_corners(&self) {
        if self.glass_active.get() {
            // DWM rounds the acrylic window itself; a region would disable that.
            return;
        }
        let size = self.size.get();
        let radius = (32.0 * self.window.scale_factor()) as i32;
        // SAFETY: A successful SetWindowRgn transfers region ownership to Windows.
        unsafe {
            let region = CreateRoundRectRgn(
                0,
                0,
                size.width as i32 + 1,
                size.height as i32 + 1,
                radius,
                radius,
            );
            if !region.is_invalid() && SetWindowRgn(self.hwnd.get(), Some(region), true) == 0 {
                let _ = DeleteObject(region.into());
            }
        }
    }

    fn paint(&self) {
        // SAFETY: WM_PAINT is balanced with BeginPaint/EndPaint. The buffer is a
        // contiguous repr(transparent) array of 32-bit pixels and stays borrowed
        // until synchronous SetDIBitsToDevice returns. Negative height is top-down.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(self.hwnd.get(), &mut paint);
            if self.visible.get() {
                let size = self.size.get();
                let width = size.width as usize;
                let height = size.height as usize;
                let length = width * height;
                let mut pixels = self.pixels.borrow_mut();
                if pixels.len() != length {
                    pixels.resize(length, Bgra::default());
                    self.dirty.set(true);
                }
                if self.dirty.replace(false) {
                    // Partial repaint tracks logical regions, so a new pixel size or
                    // scale with an unchanged layout would leave old pixels at the
                    // wrong stride. Repaint everything for that frame.
                    let frame = (size, self.window.scale_factor());
                    if self.rendered.replace(frame) != frame {
                        self.renderer
                            .set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                        self.renderer.render(&mut pixels, width);
                        self.renderer
                            .set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                    } else {
                        self.renderer.render(&mut pixels, width);
                    }
                }
                let bitmap = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: size.width as i32,
                        biHeight: -(size.height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetDIBitsToDevice(
                    dc,
                    0,
                    0,
                    size.width,
                    size.height,
                    0,
                    0,
                    0,
                    size.height,
                    pixels.as_ptr().cast(),
                    &bitmap,
                    DIB_RGB_COLORS,
                );
            }
            let _ = EndPaint(self.hwnd.get(), &paint);
        }
    }

    fn pointer_position(&self, parameter: LPARAM) -> LogicalPosition {
        let x = (parameter.0 as u16) as i16;
        let y = ((parameter.0 >> 16) as u16) as i16;
        LogicalPosition::new(
            f32::from(x) / self.window.scale_factor(),
            f32::from(y) / self.window.scale_factor(),
        )
    }
}

impl WindowAdapter for NativeWindow {
    fn window(&self) -> &Window {
        &self.window
    }
    fn size(&self) -> PhysicalSize {
        self.size.get()
    }
    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
    fn set_visible(&self, visible: bool) -> Result<(), PlatformError> {
        let was_visible = self.visible.replace(visible);
        if self.role == WindowRole::Overlay {
            return self.fade_passive(visible, was_visible);
        }
        if self.role == WindowRole::Notification {
            let visibility = if visible {
                SWP_SHOWWINDOW
            } else {
                SWP_HIDEWINDOW
            };
            // SAFETY: SetWindowPos changes visibility on the owning thread without
            // activating the window or inheriting the launcher’s show command.
            if let Err(error) = unsafe {
                SetWindowPos(
                    self.handle(),
                    None,
                    0,
                    0,
                    0,
                    0,
                    visibility | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                )
            } {
                self.visible.set(was_visible);
                return Err(PlatformError::Other(error.to_string()));
            }
            self.request_redraw();
            return Ok(());
        }
        if visible {
            self.position_at_top();
            self.request_redraw();
        } else {
            self.hover_monitor.set(None);
        }
        if was_visible != visible {
            self.sync_hover_timer();
        }
        // SAFETY: The HWND is valid and the window is deliberately shown without focus.
        unsafe {
            if visible {
                self.escape_was_down
                    .set(GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0);
                self.mouse_was_down.set(
                    GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0,
                );
                SetTimer(Some(self.hwnd.get()), VISIBLE_INPUT_TIMER, 50, None);
            } else {
                let _ = KillTimer(Some(self.hwnd.get()), VISIBLE_INPUT_TIMER);
                if self.pointer_down.replace(false) {
                    self.dispatch(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(-1.0, -1.0),
                        button: PointerEventButton::Left,
                    });
                    if GetCapture() == self.hwnd.get() {
                        let _ = ReleaseCapture();
                    }
                }
            }
            let slide = self.slide.get().filter(|_| self.animation_enabled.get());
            if let Some(slide) = slide {
                // Reopened mid-exit or closed mid-entrance: turn around in place.
                if slide.exiting == visible {
                    self.slide.set(Some(slide.reversed(Instant::now())));
                }
                self.start_frame_clock();
            } else if was_visible != visible
                && self.animation_enabled.get()
                && self.begin_slide(!visible)
            {
                if visible {
                    let _ = ShowWindow(self.hwnd.get(), SW_SHOWNOACTIVATE);
                }
                self.start_transition_clock();
            } else if self.animation_enabled.get()
                && (was_visible != visible || self.fade.get().is_some())
            {
                let from = if visible && !was_visible && self.fade.get().is_none() {
                    0
                } else {
                    self.opacity.get()
                };
                self.fade.set(Some(Fade {
                    started: Instant::now(),
                    from,
                    to: if visible { 255 } else { 0 },
                    seconds: FADE_SECONDS,
                }));
                self.opacity.set(from);
                let _ = SetLayeredWindowAttributes(
                    self.hwnd.get(),
                    windows::Win32::Foundation::COLORREF(0),
                    from,
                    LWA_ALPHA,
                );
                if visible {
                    let _ = ShowWindow(self.hwnd.get(), SW_SHOWNOACTIVATE);
                }
                self.start_transition_clock();
            } else {
                self.finish_transition();
                let _ = ShowWindow(
                    self.hwnd.get(),
                    if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                );
            }
        }
        Ok(())
    }
    fn request_redraw(&self) {
        self.dirty.set(true);
        if self.visible.get() {
            // SAFETY: Invalidation posts a paint request; no Slint properties are read.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
            }
        }
    }
    fn set_size(&self, size: WindowSize) {
        self.resize(size.to_physical(self.window.scale_factor()));
    }
    fn position(&self) -> Option<PhysicalPosition> {
        let mut rect = RECT::default();
        // SAFETY: rect is an initialized output structure and HWND is valid.
        unsafe {
            GetWindowRect(self.hwnd.get(), &mut rect).ok()?;
        }
        Some(PhysicalPosition::new(rect.left, rect.top))
    }
    fn set_position(&self, position: WindowPosition) {
        let position = position.to_physical(self.window.scale_factor());
        // SAFETY: This changes only the position of our window without activation.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                position.x,
                position.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn high_contrast() -> bool {
    let mut info = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes one initialized HIGHCONTRASTW whose
    // cbSize is supplied exactly; no pointers escape the call.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some((&mut info as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_ok() && info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        self.stop_frame_clock();
        if self.role == WindowRole::Flyout && !self.hwnd.get().is_invalid() {
            self.shared.hwnd.store(0, Ordering::Release);
        }
        // SAFETY: Clear the borrowed userdata pointer before destroying the window;
        // subsequent destroy messages fall through to DefWindowProc.
        unsafe {
            SetWindowLongPtrW(self.hwnd.get(), GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd.get());
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE supplies CREATESTRUCTW. Its lpCreateParams points to a
    // stable NativeWindow Rc allocation alive until userdata is cleared in Drop.
    // Messages execute serially on its owning thread; all mutation uses Cell/RefCell.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const NativeWindow;
        let Some(window) = pointer.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        if window.role != WindowRole::Flyout && message == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        if message == window.taskbar_created.get() && message != 0 {
            window.emit(NativeEvent::TrayCreated);
            return LRESULT(0);
        }
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                window.paint();
                return LRESULT(0);
            }
            WM_CLOSE => {
                window.dispatch(WindowEvent::CloseRequested);
                return LRESULT(0);
            }
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_SETFOCUS | WM_KILLFOCUS => {
                window.dispatch(WindowEvent::WindowActiveChanged(message == WM_SETFOCUS));
            }
            WM_KEYDOWN | WM_KEYUP if window.visible.get() => {
                use slint::platform::Key;
                let key = VIRTUAL_KEY(wparam.0 as u16);
                let repeat = message == WM_KEYDOWN && (lparam.0 & (1 << 30)) != 0;
                if key == VK_ESCAPE {
                    window.escape_was_down.set(message == WM_KEYDOWN);
                    if message == WM_KEYDOWN && !repeat {
                        window.emit(NativeEvent::Escape);
                    }
                    return LRESULT(0);
                }
                let text = match key {
                    VK_TAB if GetKeyState(i32::from(VK_SHIFT.0)) < 0 => Key::Backtab.into(),
                    VK_TAB => Key::Tab.into(),
                    VK_RETURN => Key::Return.into(),
                    VK_SPACE => " ".into(),
                    VK_LEFT => Key::LeftArrow.into(),
                    VK_RIGHT => Key::RightArrow.into(),
                    VK_UP => Key::UpArrow.into(),
                    VK_DOWN => Key::DownArrow.into(),
                    _ => return DefWindowProcW(hwnd, message, wparam, lparam),
                };
                if repeat && matches!(key, VK_RETURN | VK_SPACE) {
                    return LRESULT(0);
                }
                if message == WM_KEYDOWN {
                    window.emit(NativeEvent::Interaction);
                    window.dispatch(WindowEvent::KeyPressed { text });
                } else {
                    window.dispatch(WindowEvent::KeyReleased { text });
                }
            }
            WM_MOUSEMOVE => {
                if !window.tracking_mouse.replace(true) {
                    let mut tracking = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    let _ = TrackMouseEvent(&mut tracking);
                }
                window.dispatch(WindowEvent::PointerMoved {
                    position: window.pointer_position(lparam),
                });
            }
            WM_MOUSELEAVE => {
                window.tracking_mouse.set(false);
                window.dispatch(WindowEvent::PointerExited);
            }
            WM_LBUTTONDOWN => {
                window.emit(NativeEvent::Interaction);
                window.pointer_down.set(true);
                SetCapture(hwnd);
                window.dispatch(WindowEvent::PointerPressed {
                    position: window.pointer_position(lparam),
                    button: PointerEventButton::Left,
                });
            }
            WM_LBUTTONUP => {
                window.pointer_down.set(false);
                let _ = ReleaseCapture();
                window.dispatch(WindowEvent::PointerReleased {
                    position: window.pointer_position(lparam),
                    button: PointerEventButton::Left,
                });
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                if window.pointer_down.replace(false) {
                    window.emit(NativeEvent::CancelInteraction);
                    // Reset Slint's pressed state without activating a control.
                    window.dispatch(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(-1.0, -1.0),
                        button: PointerEventButton::Left,
                    });
                    if GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                }
            }
            WM_MOUSEWHEEL => {
                let mut point = windows::Win32::Foundation::POINT {
                    x: (lparam.0 as u16) as i16 as i32,
                    y: ((lparam.0 >> 16) as u16) as i16 as i32,
                };
                if ScreenToClient(hwnd, &mut point).as_bool() {
                    window.emit(NativeEvent::Interaction);
                    window.dispatch(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(
                            point.x as f32 / window.window.scale_factor(),
                            point.y as f32 / window.window.scale_factor(),
                        ),
                        delta_x: 0.0,
                        delta_y: ((wparam.0 >> 16) as u16) as i16 as f32 / 120.0 * 102.0,
                    });
                }
            }
            WM_DPICHANGED => {
                window.end_slide();
                let size = window.size.get().to_logical(window.window.scale_factor());
                let scale = (wparam.0 as u16) as f32 / 96.0;
                window.dispatch(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
                window.resize(size.to_physical(scale));
                if window.role == WindowRole::Flyout {
                    let _ = PostMessageW(Some(hwnd), REPOSITION_MESSAGE, WPARAM(0), LPARAM(0));
                }
            }
            WM_TIMER if wparam.0 == TIMER => {
                let _ = KillTimer(Some(hwnd), TIMER);
            }
            WM_TIMER if wparam.0 == VISIBLE_INPUT_TIMER => {
                window.check_visible_input();
            }
            FRAME_MESSAGE => {
                window.handle_frame();
            }
            WM_TIMER if wparam.0 == HOVER_TIMER => {
                window.check_hover();
            }
            WM_HOTKEY if wparam.0 == 1 || wparam.0 == 2 => {
                window.emit(NativeEvent::Shortcut);
            }
            super::instance::SHOW_MESSAGE => {
                window.emit(if wparam.0 == 1 {
                    NativeEvent::ManualLaunch
                } else {
                    NativeEvent::Show
                });
            }
            super::instance::EXIT_MESSAGE => {
                window.emit(NativeEvent::Exit);
            }
            super::instance::RELOAD_MESSAGE => {
                window.emit(NativeEvent::Reload);
            }
            crate::tray::CALLBACK_MESSAGE => match lparam.0 as u32 & 0xFFFF {
                windows::Win32::UI::Shell::NIN_SELECT | crate::tray::KEY_SELECT => {
                    window.emit(NativeEvent::Toggle)
                }
                WM_CONTEXTMENU => window.emit(NativeEvent::TrayMenu),
                _ => {}
            },
            WM_DISPLAYCHANGE => {
                if window.role == WindowRole::Flyout && window.visible.get() {
                    window.position_at_top();
                }
            }
            WM_SETTINGCHANGE => {
                if window.role == WindowRole::Flyout && window.visible.get() {
                    window.position_at_top();
                }
                if window.role == WindowRole::Flyout {
                    window.emit(NativeEvent::SettingsChanged);
                }
            }
            REPOSITION_MESSAGE => {
                if window.visible.get() {
                    window.position_at_top();
                }
            }
            WM_POWERBROADCAST if wparam.0 == 0x12 || wparam.0 == 0x07 => {
                window.emit(NativeEvent::Resume);
            }
            PROXY_MESSAGE => {
                window.shared.drain();
                return LRESULT(0);
            }
            QUIT_MESSAGE => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
        LRESULT(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_pixel_blends_premultiplied_color() {
        let mut pixel = Bgra::from_rgb(100, 80, 60);
        pixel.blend(PremultipliedRgbaColor {
            red: 100,
            green: 0,
            blue: 0,
            alpha: 128,
        });
        assert_eq!(pixel.0.to_le_bytes(), [30, 40, 150, 255]);
        pixel.blend(PremultipliedRgbaColor {
            red: 1,
            green: 2,
            blue: 3,
            alpha: 255,
        });
        assert_eq!(pixel.0.to_le_bytes(), [3, 2, 1, 255]);
    }

    #[test]
    fn transparent_pixels_stay_premultiplied() {
        let mut pixel = Bgra::background();
        assert_eq!(pixel.0, 0);
        pixel.blend(PremultipliedRgbaColor {
            red: 50,
            green: 40,
            blue: 30,
            alpha: 100,
        });
        assert_eq!(pixel.0.to_le_bytes(), [30, 40, 50, 100]);
    }

    #[test]
    fn entrance_starts_above_the_screen_and_ends_in_place() {
        let start = entrance_start(60, 196, 0, true, 24);
        assert_eq!(start + 196, 0, "fully above the monitor at the start");
        assert_eq!(entrance_frame(start, 60, 0.0), (start, 0));
        assert_eq!(entrance_frame(start, 60, 1.0), (60, 255));
        let (mid, opacity) = entrance_frame(start, 60, 0.5);
        assert!(mid > start && mid < 60 && opacity == 255);
        let (early, _) = entrance_frame(start, 60, 0.1);
        let (late, _) = entrance_frame(start, 60, 0.9);
        assert!(
            early - start > 60 - late,
            "eases out: fast first, slow last"
        );
    }

    #[test]
    fn short_entrance_stays_on_its_monitor() {
        // Another monitor above, or a bottom placement: slide a short way only.
        assert_eq!(entrance_start(1100, 196, 1080, false, 24), 1080);
        assert_eq!(entrance_start(800, 196, 0, false, 24), 776);
        assert_eq!(entrance_start(-5, 196, -10, false, 24), -10);
    }

    #[test]
    fn exit_plays_the_entrance_backwards_and_turns_around_in_place() {
        let started = Instant::now();
        let at = |fraction: f32| started + Duration::from_secs_f32(fraction * SLIDE_SECONDS);
        let entrance = Slide {
            started,
            target: (100, 60),
            start_top: -136,
            exiting: false,
        };
        let exit = Slide {
            exiting: true,
            ..entrance
        };
        assert_eq!(exit.frame(at(0.0)), (60, 255), "leaves from its placement");
        assert_eq!(exit.frame(at(1.0)), (-136, 0), "ends off screen");
        assert_eq!(exit.frame(at(0.3)), entrance.frame(at(0.7)));
        // Reopening 30% into the exit continues from the same frame, heading in.
        let reopened = exit.reversed(at(0.3));
        assert!(!reopened.exiting);
        let (top, opacity) = reopened.frame(at(0.3));
        let (expected_top, expected_opacity) = exit.frame(at(0.3));
        assert!((top - expected_top).abs() <= 1 && opacity.abs_diff(expected_opacity) <= 1);
        assert_eq!(reopened.frame(at(0.6)), (60, 255));
    }

    #[test]
    fn accent_color_is_abgr() {
        assert_eq!(accent_color([0x11, 0x22, 0x33], 0x80), 0x8033_2211);
    }
}
